mod recovery;
pub(crate) use recovery::scheme_guard;
mod launch;
mod watch;
mod working;

use crate::sense::Mode;
use std::{
    io::{self, Read, Write},
    mem::size_of,
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0},
        Graphics::Gdi::{
            BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetObjectW, SelectObject,
        },
        System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

const CN: &[u8] = include_bytes!("../assets/cn.cur");
const EN: &[u8] = include_bytes!("../assets/en.cur");
const CAPS: &[u8] = include_bytes!("../assets/caps.cur");

/// Only this child owns the system cursor. A closed pipe also restores it after a parent crash.
pub struct Pointer {
    executable: std::path::PathBuf,
    child: Option<launch::Worker>,
    last: Option<Mode>,
    next_check: Instant,
    all_cursors: bool,
    remote_pulse: bool,
    pulse_allowed: bool,
}

impl Pointer {
    pub fn new(executable: std::path::PathBuf) -> Self {
        Self {
            executable,
            child: None,
            last: None,
            next_check: Instant::now(),
            all_cursors: true,
            remote_pulse: true,
            pulse_allowed: true,
        }
    }
    pub fn configure(&mut self, all_cursors: bool, remote_pulse: bool) {
        if self.all_cursors == all_cursors && self.remote_pulse == remote_pulse {
            return;
        }
        self.all_cursors = all_cursors;
        self.remote_pulse = remote_pulse;
        self.stop();
    }
    pub fn set_pulse_allowed(&mut self, allowed: bool) {
        if self.pulse_allowed == allowed {
            return;
        }
        self.pulse_allowed = allowed;
        if self.child.is_some() {
            let effective = self.remote_pulse && self.pulse_allowed;
            self.send(if effective { 6 } else { 5 });
        }
    }
    pub fn is_active(&self) -> bool {
        matches!(self.last, Some(Mode::Cn | Mode::En | Mode::Caps))
    }
    pub fn set(&mut self, mode: Mode) {
        let changed = self.last != Some(mode);
        if !changed && Instant::now() < self.next_check {
            return;
        }
        if self.child.is_none() {
            if mode == Mode::Unknown {
                return;
            }
            self.child = launch::Worker::start_with(
                &self.executable,
                self.all_cursors,
                self.remote_pulse && self.pulse_allowed,
            )
            .ok();
        }
        let command = match mode {
            Mode::Unknown => 0,
            Mode::Cn => 1,
            Mode::En => 2,
            Mode::Caps => 3,
        };
        if self.send(command) {
            self.last = Some(mode);
            // Allow one early retry after the IME settles; idle heartbeats remain infrequent.
            self.next_check = Instant::now()
                + if changed {
                    Duration::from_millis(90)
                } else {
                    Duration::from_secs(1)
                };
        }
    }

    fn send(&mut self, byte: u8) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        if child.input.write_all(&[byte]).is_ok() {
            return true;
        }
        self.stop();
        false
    }

    pub fn scheme_changed(&mut self) {
        if self.child.is_some() {
            self.send(4);
        }
        self.last = None;
    }

    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            child.close_and_wait();
        }
        self.last = None;
    }
}
impl Drop for Pointer {
    fn drop(&mut self) {
        self.stop();
    }
}

enum CursorSource {
    File(std::path::PathBuf),
    Animation(working::Animation),
}
impl CursorSource {
    fn load(&self) -> HCURSOR {
        match self {
            Self::File(path) => load_cursor_file(path),
            Self::Animation(animation) => animation.load(),
        }
    }
}

struct Cursor(HCURSOR, Option<CursorSource>);
impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            DestroyCursor(self.0);
        }
    }
}
impl Cursor {
    fn copy(handle: HCURSOR) -> Option<Self> {
        if handle.is_null() {
            return None;
        }
        let copied = unsafe { CopyIcon(handle) };
        (!copied.is_null()).then_some(Self(copied, None))
    }
    fn install(&self, role: SYSTEM_CURSOR_ID) -> bool {
        unsafe {
            // SetSystemCursor consumes its argument. Reload multi-resolution cursor
            // files directly so Windows picks the crisp frame for the active pointer size.
            let handle = match &self.1 {
                Some(source) => source.load(),
                None => CopyIcon(self.0),
            };
            !handle.is_null() && SetSystemCursor(handle, role) != 0
        }
    }
}

fn size_of_cursor(handle: HCURSOR) -> i32 {
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(handle, &mut info) != 0 {
            let mut bitmap = BITMAP::default();
            GetObjectW(
                info.hbmMask,
                size_of::<BITMAP>() as i32,
                (&mut bitmap as *mut BITMAP).cast(),
            );
            if !info.hbmColor.is_null() {
                DeleteObject(info.hbmColor);
            }
            if !info.hbmMask.is_null() {
                DeleteObject(info.hbmMask);
            }
            if bitmap.bmWidth > 0 {
                return bitmap.bmWidth;
            }
        }
        GetSystemMetrics(SM_CXCURSOR).max(16)
    }
}

fn word(b: &[u8]) -> u16 {
    u16::from_le_bytes(b[..2].try_into().unwrap())
}
fn dword(b: &[u8]) -> usize {
    u32::from_le_bytes(b[..4].try_into().unwrap()) as usize
}

fn tint_cur_file(data: &[u8], rgb: [u8; 3]) -> Option<Vec<u8>> {
    let mut out = data.to_vec();
    let count = word(data.get(4..6)?) as usize;
    let dir_end = 6usize.checked_add(count.checked_mul(16)?)?;
    for entry in data.get(6..dir_end)?.chunks_exact(16) {
        let width = if entry[0] == 0 {
            256
        } else {
            usize::from(entry[0])
        };
        let height = if entry[1] == 0 {
            256
        } else {
            usize::from(entry[1])
        };
        let offset = dword(&entry[12..]);
        let dib_header = dword(data.get(offset..offset.checked_add(4)?)?);
        let start = offset.checked_add(dib_header)?;
        let length = width.checked_mul(height)?.checked_mul(4)?;
        tint(out.get_mut(start..start.checked_add(length)?)?, rgb);
    }
    Some(out)
}

fn cursor_cache_dir() -> io::Result<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("InputTipRust").join("cursors").join("v2");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn ensure_cached_file_lazy(
    name: &str,
    expected_len: usize,
    build: impl FnOnce() -> Option<Vec<u8>>,
) -> io::Result<std::path::PathBuf> {
    let path = cursor_cache_dir()?.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == expected_len as u64) {
        return Ok(path);
    }
    let bytes = build().ok_or_else(|| io::Error::other("cursor artwork build failed"))?;
    let temp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, &bytes)?;
    if std::fs::rename(&temp, &path).is_err() {
        if std::fs::metadata(&path).is_ok_and(|m| m.len() == expected_len as u64) {
            let _ = std::fs::remove_file(&temp);
            return Ok(path);
        }
        let _ = std::fs::remove_file(&path);
        if let Err(retry_err) = std::fs::rename(&temp, &path) {
            let _ = std::fs::remove_file(&temp);
            if std::fs::metadata(&path).is_ok_and(|m| m.len() == expected_len as u64) {
                return Ok(path);
            }
            return Err(retry_err);
        }
    }
    Ok(path)
}

pub(super) fn load_cursor_file(path: &std::path::Path) -> HCURSOR {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        LoadImageW(
            null_mut(),
            wide.as_ptr(),
            IMAGE_CURSOR,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        ) as HCURSOR
    }
}

// Embedded .cur files are ICO directories. RT_CURSOR adds two hotspot WORDs to the chosen DIB.
#[cfg(test)]
fn load_variant(data: &[u8], size: i32) -> Option<Cursor> {
    create_variant(data, size, Artwork::Original)
}
#[cfg(test)]
enum Artwork {
    Original,
    Tint([u8; 3]),
}

#[cfg(test)]
fn create_variant(data: &[u8], size: i32, artwork: Artwork) -> Option<Cursor> {
    let count = word(&data[4..]) as usize;
    let entry = data[6..6 + count * 16]
        .chunks_exact(16)
        .min_by_key(|entry| {
            let width = i32::from(entry[0]);
            ((width - size).abs(), width < size)
        })?;
    let offset = dword(&entry[12..]);
    let payload = data.get(offset..offset.checked_add(dword(&entry[8..]))?)?;
    let mut resource = Vec::with_capacity(payload.len() + 4);
    resource.extend_from_slice(&entry[4..8]);
    resource.extend_from_slice(payload);
    if let Artwork::Tint([red, green, blue]) = artwork {
        let start = 4 + dword(payload);
        let length = usize::from(entry[0]) * usize::from(entry[1]) * 4;
        tint(
            resource.get_mut(start..start.checked_add(length)?)?,
            [red, green, blue],
        );
    }
    let handle = unsafe {
        CreateIconFromResourceEx(
            resource.as_ptr(),
            resource.len() as u32,
            0,
            0x30000,
            size,
            size,
            0,
        )
    };
    (!handle.is_null()).then_some(Cursor(handle, None))
}

fn tint(pixels: &mut [u8], [red, green, blue]: [u8; 3]) {
    for px in pixels.chunks_exact_mut(4) {
        let r = u32::from(px[2]);
        let chroma = r.saturating_sub(u32::from(px[0].max(px[1])));
        if chroma == 0 {
            continue;
        }
        let amount = ((chroma * 255 + 85) / 170).min(r);
        for (out, channel) in px[..3].iter_mut().zip([blue, green, red]) {
            *out = (r - amount + (amount * u32::from(channel) + 127) / 255) as u8;
        }
    }
}

pub fn tray_icon(mode: Mode) -> HICON {
    let data = match mode {
        Mode::Cn => CN,
        Mode::En => EN,
        Mode::Caps => CAPS,
        Mode::Unknown => return null_mut(),
    };
    let size = u32::from_le_bytes(data[14..18].try_into().unwrap());
    let offset = u32::from_le_bytes(data[18..22].try_into().unwrap()) as usize;
    unsafe { CreateIconFromResourceEx(data[offset..].as_ptr(), size, 1, 0x30000, 24, 24, 0) }
}

const ARROW: &[u8] = include_bytes!("../assets/base-arrow.cur");
const HAND: &[u8] = include_bytes!("../assets/base-hand.cur");
const SIZEALL: &[u8] = include_bytes!("../assets/base-sizeall.cur");
const SIZEWE: &[u8] = include_bytes!("../assets/base-sizewe.cur");
const SIZENS: &[u8] = include_bytes!("../assets/base-sizens.cur");
const SIZENWSE: &[u8] = include_bytes!("../assets/base-sizenwse.cur");
const SIZENESW: &[u8] = include_bytes!("../assets/base-sizenesw.cur");
const CROSS: &[u8] = include_bytes!("../assets/base-cross.cur");
const NO: &[u8] = include_bytes!("../assets/base-no.cur");
const PALETTE: [[u8; 3]; 3] = [[232, 78, 80], [99, 112, 240], [84, 143, 35]];
const CORE_ROLES: [SYSTEM_CURSOR_ID; 4] = [OCR_NORMAL, OCR_IBEAM, OCR_HAND, OCR_APPSTARTING];
const ALL_ROLES: [SYSTEM_CURSOR_ID; 11] = [
    OCR_NORMAL,
    OCR_IBEAM,
    OCR_HAND,
    OCR_APPSTARTING,
    OCR_SIZEALL,
    OCR_SIZEWE,
    OCR_SIZENS,
    OCR_SIZENWSE,
    OCR_SIZENESW,
    OCR_CROSS,
    OCR_NO,
];

// Match a client-owned copy by its silhouette, independently of the previous state colour
// and DPI. Unrelated application cursors must not receive synthetic leave/enter notifications.
#[derive(Clone, Copy)]
struct Outline([u32; 24]);

pub(super) fn cursor_color(handle: HCURSOR) -> Option<usize> {
    let pixels = Outline::raster_on(handle, 0, 0x0080_8080)?;
    let mut votes = [0u32; 3];
    for pixel in pixels {
        let r = (pixel >> 16) as u8;
        let g = (pixel >> 8) as u8;
        let b = pixel as u8;
        if r > g.max(b).saturating_add(25) {
            votes[0] += 1;
        } else if b > r.max(g).saturating_add(25) {
            votes[1] += 1;
        } else if g > r.max(b).saturating_add(25) {
            votes[2] += 1;
        }
    }
    let total: u32 = votes.iter().sum();
    let (best, &count) = votes.iter().enumerate().max_by_key(|&(_, v)| v)?;
    (count >= 4 && count * 10 >= total * 7).then_some(best)
}

const OUTLINE_BACK: u32 = 0x00345BFF;
impl Outline {
    fn of(cursor: HCURSOR) -> Option<Self> {
        const SIDE: usize = 24;
        const BACK: u32 = OUTLINE_BACK;
        let pixels = Self::raster(cursor, 0)?;
        let mut rows = [0; SIDE];
        for (y, row) in rows.iter_mut().enumerate() {
            for x in 0..SIDE {
                let pixel = pixels[y * SIDE + x];
                if [0, 8, 16]
                    .into_iter()
                    .any(|shift| ((pixel >> shift) as u8).abs_diff((BACK >> shift) as u8) > 12)
                {
                    *row |= 1_u32 << x;
                }
            }
        }
        // GDI can erase single-pixel strokes when shrinking a monochrome
        // system I-beam. Sample before reduction if the first pass lost it.
        if rows.iter().map(|r| r.count_ones()).sum::<u32>() < 6 {
            let detailed = Self::draw::<2304>(cursor, 0, BACK, 48)?;
            for (i, &pixel) in detailed.iter().enumerate() {
                if [0, 8, 16].into_iter().any(|shift| {
                    ((pixel >> shift) as u8).abs_diff((BACK >> shift) as u8) > 12
                }) {
                    rows[i / 48 / 2] |= 1 << ((i % 48) / 2);
                }
            }
        }
        Some(Outline(rows))
    }
    fn raster(cursor: HCURSOR, step: u32) -> Option<[u32; 24 * 24]> {
        Self::raster_on(cursor, step, OUTLINE_BACK)
    }
    fn raster_on(cursor: HCURSOR, step: u32, back: u32) -> Option<[u32; 24 * 24]> {
        Self::draw(cursor, step, back, 24)
    }
    fn draw<const N: usize>(cursor: HCURSOR, step: u32, back: u32, side: usize) -> Option<[u32; N]> {
        assert_eq!(N, side * side);
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: side as i32,
                    biHeight: -(side as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            let result = if old.is_null() || bits.is_null() {
                None
            } else {
                let pixels = bits.cast::<u32>();
                for i in 0..N {
                    pixels.add(i).write(back);
                }
                let drawn = DrawIconEx(
                    dc,
                    0,
                    0,
                    cursor,
                    side as i32,
                    side as i32,
                    step,
                    null_mut(),
                    DI_NORMAL | DI_NOMIRROR,
                ) != 0
                    && GdiFlush() != 0;
                drawn.then(|| std::array::from_fn(|i| pixels.add(i).read() & 0x00ff_ffff))
            };
            if !old.is_null() {
                SelectObject(dc, old);
            }
            DeleteObject(bmp);
            DeleteDC(dc);
            result
        }
    }

    fn resembles(&self, other: &Self) -> bool {
        let mut union = 0;
        let mut difference = 0;
        for (&a, &b) in self.0.iter().zip(&other.0) {
            union += (a | b).count_ones();
            difference += (a ^ b).count_ones();
        }
        union >= 6 && difference * 5 <= union
    }
}

struct Role {
    id: SYSTEM_CURSOR_ID,
    original: Cursor,
    variants: Option<[Cursor; 3]>,
    outlines: [Option<Outline>; 4],
    installed: u8, // 0 = original, 1..=3 = state index + 1.
}

impl Role {
    pub(super) fn system_image(id: SYSTEM_CURSOR_ID, index: usize) -> Option<Cursor> {
        let state = ["cn", "en", "caps"].get(index)?;
        let rgb = PALETTE[index];
        let (role_name, ext, expected_len, path) = match id {
            OCR_NORMAL => (
                "arrow",
                "cur",
                ARROW.len(),
                ensure_cached_file_lazy(&format!("arrow-{state}.cur"), ARROW.len(), || {
                    tint_cur_file(ARROW, rgb)
                }),
            ),
            OCR_IBEAM => {
                let raw = [CN, EN, CAPS][index];
                (
                    "ibeam",
                    "cur",
                    raw.len(),
                    ensure_cached_file_lazy(&format!("ibeam-{state}.cur"), raw.len(), || {
                        Some(raw.to_vec())
                    }),
                )
            }
            OCR_HAND => (
                "hand",
                "cur",
                HAND.len(),
                ensure_cached_file_lazy(&format!("hand-{state}.cur"), HAND.len(), || {
                    tint_cur_file(HAND, rgb)
                }),
            ),
            OCR_APPSTARTING => (
                "working",
                "ani",
                working::template_len(),
                ensure_cached_file_lazy(
                    &format!("working-{state}.ani"),
                    working::template_len(),
                    || working::tinted_ani(index),
                ),
            ),
            OCR_SIZEALL => (
                "sizeall",
                "cur",
                SIZEALL.len(),
                ensure_cached_file_lazy(&format!("sizeall-{state}.cur"), SIZEALL.len(), || {
                    tint_cur_file(SIZEALL, rgb)
                }),
            ),
            OCR_SIZEWE => (
                "sizewe",
                "cur",
                SIZEWE.len(),
                ensure_cached_file_lazy(&format!("sizewe-{state}.cur"), SIZEWE.len(), || {
                    tint_cur_file(SIZEWE, rgb)
                }),
            ),
            OCR_SIZENS => (
                "sizens",
                "cur",
                SIZENS.len(),
                ensure_cached_file_lazy(&format!("sizens-{state}.cur"), SIZENS.len(), || {
                    tint_cur_file(SIZENS, rgb)
                }),
            ),
            OCR_SIZENWSE => (
                "sizenwse",
                "cur",
                SIZENWSE.len(),
                ensure_cached_file_lazy(&format!("sizenwse-{state}.cur"), SIZENWSE.len(), || {
                    tint_cur_file(SIZENWSE, rgb)
                }),
            ),
            OCR_SIZENESW => (
                "sizenesw",
                "cur",
                SIZENESW.len(),
                ensure_cached_file_lazy(&format!("sizenesw-{state}.cur"), SIZENESW.len(), || {
                    tint_cur_file(SIZENESW, rgb)
                }),
            ),
            OCR_CROSS => (
                "cross",
                "cur",
                CROSS.len(),
                ensure_cached_file_lazy(&format!("cross-{state}.cur"), CROSS.len(), || {
                    tint_cur_file(CROSS, rgb)
                }),
            ),
            OCR_NO => (
                "no",
                "cur",
                NO.len(),
                ensure_cached_file_lazy(&format!("no-{state}.cur"), NO.len(), || {
                    tint_cur_file(NO, rgb)
                }),
            ),
            _ => return None,
        };
        let _ = (role_name, ext, expected_len);
        let path = path.ok()?;
        let handle = load_cursor_file(&path);
        (!handle.is_null()).then_some(Cursor(handle, Some(CursorSource::File(path))))
    }
    fn capture(id: SYSTEM_CURSOR_ID, preload_all_variants: bool) -> Option<Self> {
        let shared = unsafe { LoadCursorW(null_mut(), id as usize as *const u16) };
        let original = working::snapshot(shared, id)?;
        let v0 = Self::system_image(id, 0)?;
        let outlines = [
            Outline::of(original.0),
            Cursor::copy(original.0).and_then(|copy| Outline::of(copy.0)),
            Outline::of(v0.0),
            Cursor::copy(v0.0).and_then(|c| Outline::of(c.0)),
        ];
        let variants = if preload_all_variants {
            Some([v0, Self::system_image(id, 1)?, Self::system_image(id, 2)?])
        } else {
            None
        };
        Some(Self {
            id,
            original,
            variants,
            outlines,
            installed: 0,
        })
    }
}

fn is_managed_template_cursor(id: SYSTEM_CURSOR_ID, handle: HCURSOR) -> bool {
    if handle.is_null() || cursor_color(handle).is_none() {
        return false;
    }
    let Some(shape) = Outline::of(handle) else {
        return false;
    };
    let Some(template) = Role::system_image(id, 0) else {
        return false;
    };
    Outline::of(template.0).is_some_and(|o| o.resembles(&shape))
        || Cursor::copy(template.0)
            .and_then(|c| Outline::of(c.0))
            .is_some_and(|o| o.resembles(&shape))
}

pub(super) fn has_orphaned_managed_cursors() -> bool {
    if ALL_ROLES.into_iter().any(|id| {
        let shared = unsafe { LoadCursorW(null_mut(), id as usize as *const u16) };
        is_managed_template_cursor(id, shared)
    }) {
        return true;
    }
    let up = unsafe { LoadCursorW(null_mut(), IDC_UPARROW) };
    !up.is_null()
        && cursor_color(up).is_some()
        && ALL_ROLES
            .into_iter()
            .any(|id| is_managed_template_cursor(id, up))
}

fn system_cursor_base() -> i32 {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut base = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Cursors"),
            w!("CursorBaseSize"),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut base as *mut u32).cast(),
            &mut bytes,
        )
    };
    if result == 0 && (16..=256).contains(&base) {
        base as i32
    } else {
        32
    }
}

struct Scheme {
    recovery: Option<recovery::Guard>,
    roles: Vec<Role>,
    pub(super) system_base: i32,
    pub(super) pulse_ready: bool,
    install: fn(&Cursor, SYSTEM_CURSOR_ID) -> bool,
}
impl Scheme {
    #[cfg(test)]
    fn capture() -> Option<Self> {
        Self::capture_with(true, true)
    }
    fn capture_with(all_cursors: bool, preload_all_variants: bool) -> Option<Self> {
        // Capture every original before replacing the first one.
        // Skip only roles for which the original animation cannot be saved.
        let system_base = system_cursor_base();
        let ids: &[SYSTEM_CURSOR_ID] = if all_cursors { &ALL_ROLES } else { &CORE_ROLES };
        let roles: Vec<_> = ids
            .iter()
            .copied()
            .filter_map(|id| Role::capture(id, preload_all_variants))
            .collect();
        if roles.is_empty() {
            return None;
        }
        Some(Self {
            recovery: None,
            roles,
            system_base,
            pulse_ready: false,
            install: Cursor::install,
        })
    }
    fn protected_with(all_cursors: bool) -> Option<Self> {
        // The guard owns its originals before we sample or change the live slots.
        let guard = recovery::Guard::start().ok()?;
        let mut scheme = Self::capture_with(all_cursors, false)?;
        scheme.roles.retain(|r| guard.has(r.id));
        if scheme.roles.is_empty() {
            return None;
        }
        scheme.pulse_ready = guard.has(OCR_UP);
        scheme.recovery = Some(guard);
        Some(scheme)
    }
    fn manages(&self, selected: HCURSOR) -> bool {
        self.role_of(selected).is_some()
    }
    pub(super) fn shared_role(&self, selected: HCURSOR) -> Option<usize> {
        self.roles.iter().position(|r| unsafe {
            LoadCursorW(null_mut(), r.id as usize as *const u16) == selected
        })
    }
    pub(super) fn is_pulse_handle(selected: HCURSOR) -> bool {
        !selected.is_null() && unsafe { LoadCursorW(null_mut(), IDC_UPARROW) == selected }
    }
    pub(super) fn apply_pulse(&mut self, role_idx: usize, index: usize) -> bool {
        if !self.pulse_ready || role_idx >= self.roles.len() {
            return false;
        }
        let source_id = self.roles[role_idx].id;
        if let Some(guard) = &mut self.recovery {
            guard.install_pulse(source_id, index as u8 + 1)
        } else if let Some(variants) = &self.roles[role_idx].variants {
            (self.install)(&variants[index], OCR_UP)
        } else {
            false
        }
    }
    fn role_of(&self, selected: HCURSOR) -> Option<usize> {
        if let Some(i) = self.shared_role(selected) {
            return Some(i);
        }
        // Stock busy, sizing and similar shapes may have the same hotspot as an I-beam.
        if [
            IDC_WAIT,
            IDC_CROSS,
            IDC_NO,
            IDC_SIZEALL,
            IDC_SIZENESW,
            IDC_SIZENWSE,
            IDC_SIZENS,
            IDC_SIZEWE,
            IDC_HELP,
            IDC_UPARROW,
            IDC_PIN,
            IDC_PERSON,
        ]
        .into_iter()
        .any(|id| unsafe { LoadCursorW(null_mut(), id) } == selected)
        {
            return None;
        }
        let shape = Outline::of(selected)?;
        self.roles.iter().position(|role| {
            role.outlines
                .iter()
                .flatten()
                .any(|known| known.resembles(&shape))
        })
    }
    fn apply(&mut self, index: usize) -> bool {
        let style = index as u8 + 1;
        for role in &mut self.roles {
            if role.installed == style {
                continue;
            }
            let ok = if let Some(guard) = &mut self.recovery {
                guard.install(role.id, style)
            } else if let Some(variants) = &role.variants {
                (self.install)(&variants[index], role.id)
            } else {
                false
            };
            if !ok {
                // The guard may have stopped between the write and its acknowledgement.
                role.installed = style;
                self.restore();
                return false;
            }
            role.installed = style;
        }
        true
    }
    fn restore(&mut self) {
        if self.roles.iter().all(|r| r.installed == 0) {
            return;
        }
        if self.recovery.as_mut().is_some_and(|g| g.restore()) {
            for role in &mut self.roles {
                role.installed = 0;
            }
            return;
        }
        for role in &mut self.roles {
            if role.installed != 0 && (self.install)(&role.original, role.id) {
                role.installed = 0;
            }
        }
    }
}
impl Drop for Scheme {
    fn drop(&mut self) {
        self.restore();
    }
}

#[derive(Default)]
struct Session {
    scheme: Option<Scheme>,
    applied: u8,
    pending_refresh: bool,
}
impl Session {
    fn command(
        &mut self,
        byte: u8,
        capture: impl FnOnce() -> Option<Scheme>,
        mut refresh: impl FnMut(&mut Scheme, u8) -> bool,
    ) -> bool {
        match byte {
            0 => {
                if self.applied != 0
                    && let Some(s) = self.scheme.as_mut()
                {
                    s.restore();
                    self.pending_refresh = true;
                }
                self.applied = 0;
            }
            mode @ 1..=3 if mode != self.applied => {
                if self.scheme.is_none() {
                    self.scheme = capture();
                }
                if let Some(s) = self.scheme.as_mut() {
                    self.applied = if s.apply(usize::from(mode - 1)) {
                        mode
                    } else {
                        0
                    };
                    self.pending_refresh = true;
                }
            }
            1..=3 => {}
            4 => {
                if let Some(mut old) = self.scheme.take() {
                    if let Some(guard) = &mut old.recovery {
                        guard.forget();
                    }
                    for role in &mut old.roles {
                        role.installed = 0;
                    }
                }
                self.applied = 0;
                self.pending_refresh = false;
            }
            5 | 6 => {}
            _ => return false,
        }
        if self.pending_refresh
            && let Some(s) = self.scheme.as_mut()
        {
            self.pending_refresh = !refresh(s, self.applied);
        }
        if self.applied == 0 && !self.pending_refresh {
            self.scheme.take();
        }
        true
    }
    fn finish(&mut self, mut refresh: impl FnMut(&mut Scheme, u8) -> bool) {
        if let Some(mut s) = self.scheme.take() {
            s.restore();
            refresh(&mut s, 0);
        }
    }
}

fn serve(
    mut pipe: impl Read,
    mut capture: impl FnMut() -> Option<Scheme>,
    mut refresh: impl FnMut(&Scheme) -> bool,
) {
    let mut state = Session::default();
    let mut byte = [0u8; 1];
    while pipe.read_exact(&mut byte).is_ok()
        && state.command(byte[0], &mut capture, |s, _| refresh(s))
    {}
    state.finish(|s, _| refresh(s));
}

pub fn worker(all_cursors: bool, remote_pulse: bool) {
    unsafe {
        let lock = CreateMutexW(null_mut(), 0, w!("Local\\InputTipRust.Pointer.v1"));
        if lock.is_null() {
            return;
        }
        if matches!(
            WaitForSingleObject(lock, 3000),
            WAIT_OBJECT_0 | WAIT_ABANDONED
        ) {
            if !watch::run(all_cursors, remote_pulse) {
                serve(
                    io::stdin().lock(),
                    || Scheme::protected_with(all_cursors),
                    |s| crate::hover::refresh(|cursor| s.manages(cursor)),
                );
            }
            ReleaseMutex(lock);
        }
        CloseHandle(lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parked_private_copies_of_the_managed_shapes_are_recognised() {
        let scheme = Scheme::capture().unwrap();
        for role in &scheme.roles {
            for source in std::iter::once(&role.original)
                .chain(role.variants.iter().flat_map(|v| v.iter()))
            {
                let copy = Cursor::copy(source.0).unwrap();
                assert!(
                    scheme.manages(copy.0),
                    "unrecognised copy of role {} (original={}, colour={:?})",
                    role.id,
                    source.0 == role.original.0,
                    cursor_color(copy.0)
                );
            }
        }
        assert!(!scheme.manages(unsafe { LoadCursorW(null_mut(), IDC_WAIT) }));
        assert!(!scheme.manages(unsafe { LoadCursorW(null_mut(), IDC_HELP) }));
        let core = Scheme::capture_with(false, true).unwrap();
        assert_eq!(core.roles.len(), 4);
        assert!(!core.manages(unsafe { LoadCursorW(null_mut(), IDC_CROSS) }));
        assert!(!core.manages(unsafe { LoadCursorW(null_mut(), IDC_SIZEWE) }));
    }

    #[test]
    fn retry_busy_hover_on_the_same_mode_without_reinstalling_roles() {
        use std::cell::Cell;
        thread_local! { static INSTALLS: Cell<u32> = const { Cell::new(0) }; }
        let mut scheme = Scheme::capture().unwrap();
        scheme.install = |_, _| {
            INSTALLS.with(|n| n.set(n.get() + 1));
            true
        };
        let role_count = scheme.roles.len() as u32;
        let mut scheme = Some(scheme);
        let mut observed = Vec::new();
        serve(
            &[1, 1, 1][..],
            || scheme.take(),
            |_| {
                observed.push(INSTALLS.with(Cell::get));
                observed.len() != 1
            },
        );
        // Apply once, retry the failed hover once, restore on EOF. The third identical
        // state does not generate an extra hover after the retry succeeded.
        assert_eq!(observed, [role_count, role_count, role_count * 2]);
        INSTALLS.with(|n| n.set(0));
    }
    #[test]
    fn cursor_color_distinguishes_state_variants_from_monochrome_cursor() {
        for (index, state) in [(0, 0), (1, 1), (2, 2)] {
            let arrow = create_variant(ARROW, 32, Artwork::Tint(PALETTE[index])).unwrap();
            assert_eq!(cursor_color(arrow.0), Some(state));
        }
        let mono = unsafe { LoadCursorW(null_mut(), IDC_CROSS) };
        assert_eq!(cursor_color(mono), None);
    }

    #[test]
    fn managed_template_cursor_detection_identifies_our_variants() {
        for id in ALL_ROLES {
            for index in 0..3 {
                let variant = Role::system_image(id, index).unwrap();
                assert!(
                    is_managed_template_cursor(id, variant.0),
                    "role {id} index {index}"
                );
            }
        }
        assert!(!is_managed_template_cursor(OCR_NORMAL, unsafe {
            LoadCursorW(null_mut(), IDC_WAIT)
        }));
    }

    #[test]
    fn uparrow_pulse_handle_is_distinct_from_managed_shared_roles() {
        let scheme = Scheme::capture().unwrap();
        assert_eq!(scheme.roles.len(), ALL_ROLES.len());
        let up = unsafe { LoadCursorW(null_mut(), IDC_UPARROW) };
        assert!(!up.is_null());
        assert!(Scheme::is_pulse_handle(up));
        for role in &scheme.roles {
            let shared = unsafe { LoadCursorW(null_mut(), role.id as usize as *const u16) };
            assert_ne!(up, shared, "role {}", role.id);
            assert!(!Scheme::is_pulse_handle(shared), "role {}", role.id);
        }
    }

    #[test]
    fn system_image_loads_all_four_roles_with_canonical_size_and_color() {
        for id in ALL_ROLES {
            for index in 0..3 {
                let cursor = Role::system_image(id, index).unwrap();
                let actual = size_of_cursor(cursor.0);
                assert!(actual >= 32, "role {id} index {index} size {actual}");
                assert_eq!(cursor_color(cursor.0), Some(index), "role {id} index {index}");
            }
        }
    }
    #[test]
    fn restore_all_changed_roles_on_eof_and_respect_new_scheme() {
        thread_local! { static LOG: std::cell::RefCell<Vec<(usize,u32)>> = const { std::cell::RefCell::new(Vec::new()) }; }
        for (commands, restore) in [
            (&[1, 1, 3][..], true),
            (&[1, 3, 0][..], true),
            (&[1, 3, 4][..], false),
        ] {
            let mut scheme = Scheme::capture().unwrap();
            let mut expected = Vec::new();
            for mode in [0, 2] {
                expected.extend(
                    scheme
                        .roles
                        .iter()
                        .map(|r| (r.variants.as_ref().unwrap()[mode].0 as usize, r.id)),
                );
            }
            if restore {
                expected.extend(scheme.roles.iter().map(|r| (r.original.0 as usize, r.id)));
            }
            scheme.install = |c, id| {
                LOG.with_borrow_mut(|s| s.push((c.0 as usize, id)));
                true
            };
            let mut snapshot = Some(scheme);
            serve(commands, || snapshot.take(), |_| true);
            LOG.with_borrow_mut(|s| assert_eq!(std::mem::take(s), expected));
        }
    }
    #[test]
    fn windows_loads_each_size_with_its_classic_state_colour_and_hotspot() {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, DeleteDC, GetPixel, SelectObject,
        };

        for (data, body_rgb) in [
            (CN, [232, 78, 80, 0]),
            (EN, [99, 112, 240, 0]),
            (CAPS, [84, 143, 35, 0]),
        ] {
            for (size, hotspot) in [
                (32, 15),
                (40, 19),
                (48, 22),
                (56, 26),
                (64, 30),
                (80, 38),
                (96, 45),
                (128, 60),
            ] {
                let cursor = load_variant(data, size).unwrap();
                assert_eq!(size_of_cursor(cursor.0), size);
                unsafe {
                    let mut info = ICONINFO::default();
                    assert_ne!(GetIconInfo(cursor.0, &mut info), 0);
                    assert_eq!(info.fIcon, 0);
                    assert_eq!((info.xHotspot, info.yHotspot), (hotspot, hotspot));
                    let dc = CreateCompatibleDC(null_mut());
                    assert!(!dc.is_null());
                    let previous = SelectObject(dc, info.hbmColor);
                    let colour = GetPixel(dc, hotspot as i32, hotspot as i32);
                    SelectObject(dc, previous);
                    DeleteDC(dc);
                    DeleteObject(info.hbmMask);
                    DeleteObject(info.hbmColor);
                    assert_eq!(colour.to_le_bytes(), body_rgb, "size {size}");
                }
            }
        }
    }
}
