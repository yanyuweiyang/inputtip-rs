//! Load the working artwork with the original animation timing and pointer hotspot.
use super::{Cursor, Outline, PALETTE, size_of_cursor, tint};
use std::{ffi::OsString, ops::Range, os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::{
    Win32::{System::Registry::*, UI::WindowsAndMessaging::*},
    core::w,
};

const TEMPLATE: &[u8] = include_bytes!("../../assets/base-working.ani");
pub(super) const fn template_len() -> usize {
    TEMPLATE.len()
}
// The generated ANI retains InputTip’s 48 consecutive steps at one jiffy (1/60 s) each.
#[cfg(test)]
pub(super) const STEPS: u32 = 48;

pub(super) struct Animation {
    bytes: Box<[u8]>,
    size: i32,
}
impl Animation {
    pub(super) fn load(&self) -> HCURSOR {
        unsafe {
            CreateIconFromResourceEx(
                self.bytes.as_ptr(),
                self.bytes.len() as u32,
                0,
                0x30000,
                self.size,
                self.size,
                0,
            )
        }
    }
    fn cursor(bytes: Vec<u8>, size: i32) -> Option<Cursor> {
        if bytes.len() > u32::MAX as usize
            || !bytes.starts_with(b"RIFF")
            || bytes.get(8..12) != Some(b"ACON")
        {
            return None;
        }
        let source = Self {
            bytes: bytes.into(),
            size,
        };
        let handle = source.load();
        (!handle.is_null()).then_some(Cursor(handle, Some(super::CursorSource::Animation(source))))
    }
}

fn dword(slice: &[u8]) -> usize {
    u32::from_le_bytes(slice[..4].try_into().unwrap()) as usize
}
fn chunks(
    bytes: &[u8],
    region: Range<usize>,
) -> impl Iterator<Item = ([u8; 4], Range<usize>)> + '_ {
    let mut pos = region.start;
    std::iter::from_fn(move || {
        let header = bytes.get(pos..pos.checked_add(8)?)?;
        let size = dword(&header[4..]);
        let start = pos + 8;
        let end = start.checked_add(size)?;
        if end > region.end {
            return None;
        }
        pos = end + (size & 1);
        Some((header[..4].try_into().unwrap(), start..end))
    })
}
fn frames() -> Option<impl Iterator<Item = Range<usize>>> {
    let (_, list) = chunks(TEMPLATE, 12..TEMPLATE.len())
        .find(|(id, r)| id == b"LIST" && TEMPLATE[r.clone()].starts_with(b"fram"))?;
    Some(
        chunks(TEMPLATE, list.start + 4..list.end)
            .filter_map(|(id, r)| (id == *b"icon").then_some(r)),
    )
}
pub(super) fn tinted_ani(index: usize) -> Option<Vec<u8>> {
    let mut bytes = TEMPLATE.to_vec();
    for frame in frames()? {
        let cur = &TEMPLATE[frame.clone()];
        // Each animation frame is a single, uncompressed 32-bit CUR image.
        let entry = cur.get(6..22)?;
        let dib = dword(&entry[12..]);
        let start = dib.checked_add(dword(cur.get(dib..dib + 4)?))?;
        let length = usize::from(entry[0]) * usize::from(entry[1]) * 4;
        tint(
            bytes.get_mut(frame)?.get_mut(start..start + length)?,
            PALETTE[index],
        );
    }
    Some(bytes)
}

fn configured_path(id: SYSTEM_CURSOR_ID) -> Option<std::path::PathBuf> {
    let name = match id {
        OCR_NORMAL => w!("Arrow"),
        OCR_IBEAM => w!("IBeam"),
        OCR_HAND => w!("Hand"),
        OCR_APPSTARTING => w!("AppStarting"),
        OCR_SIZEALL => w!("SizeAll"),
        OCR_SIZEWE => w!("SizeWE"),
        OCR_SIZENS => w!("SizeNS"),
        OCR_SIZENWSE => w!("SizeNWSE"),
        OCR_SIZENESW => w!("SizeNESW"),
        OCR_CROSS => w!("Crosshair"),
        OCR_NO => w!("No"),
        OCR_UP => w!("UpArrow"),
        _ => return None,
    };
    unsafe {
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        let mut length = 0u32;
        let read = |data, bytes| {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Control Panel\\Cursors"),
                name,
                flags,
                null_mut(),
                data,
                bytes,
            )
        };
        if read(null_mut(), &mut length) != 0 || length < 4 {
            return None;
        }
        let mut wide = vec![0u16; (length as usize).div_ceil(2)];
        if read(wide.as_mut_ptr().cast(), &mut length) != 0 {
            return None;
        }
        let end = wide.iter().position(|c| *c == 0)?;
        if end == 0 {
            return None;
        }
        Some(OsString::from_wide(&wide[..end]).into())
    }
}

fn configured_animation(id: SYSTEM_CURSOR_ID) -> Option<Vec<u8>> {
    std::fs::read(configured_path(id)?).ok()
}

pub(super) fn matches_configured(shared: HCURSOR, id: SYSTEM_CURSOR_ID) -> bool {
    if shared.is_null() {
        return false;
    }
    let Some(path) = configured_path(id) else {
        return false;
    };
    let handle = super::load_cursor_file(&path);
    if handle.is_null() {
        return false;
    }
    let loaded = Cursor(handle, None);
    Outline::raster(shared, 0)
        .zip(Outline::raster(loaded.0, 0))
        .is_some_and(|(a, b)| a == b)
}

pub(super) fn snapshot(shared: HCURSOR, id: SYSTEM_CURSOR_ID) -> Option<Cursor> {
    snapshot_with(shared, || configured_animation(id))
}

fn snapshot_with(shared: HCURSOR, source: impl FnOnce() -> Option<Vec<u8>>) -> Option<Cursor> {
    if shared.is_null() {
        return None;
    }
    // Static cursors ignore the animation step. Animated handles reject an out-
    // of-range step; CopyIcon/CopyImage would silently save only the first frame.
    let first = Outline::raster(shared, 0)?;
    if Outline::raster(shared, 0x10000).is_some() {
        return Cursor::copy(shared);
    }
    let copy = Animation::cursor(source()?, size_of_cursor(shared))?;
    if Outline::raster(copy.0, 0)? != first
        || [1, 7, 23, 47]
            .into_iter()
            .any(|i| Outline::raster(copy.0, i) != Outline::raster(shared, i))
    {
        return None;
    }
    Some(copy)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn working_artwork_animates_and_a_saved_animation_can_be_recreated() {
        let red = Animation::cursor(tinted_ani(0).unwrap(), 48).unwrap();
        let blue = Animation::cursor(tinted_ani(1).unwrap(), 48).unwrap();
        assert_ne!(Outline::raster(red.0, 0), Outline::raster(blue.0, 0));
        assert_ne!(Outline::raster(red.0, 0), Outline::raster(red.0, 12));
        assert!(Outline::raster(red.0, STEPS - 1).is_some());
        assert!(Outline::raster(red.0, STEPS).is_none());
        let bytes = match red.1.as_ref().unwrap() {
            super::super::CursorSource::Animation(anim) => anim.bytes.to_vec(),
            super::super::CursorSource::File(_) => panic!("expected animation"),
        };
        let saved = snapshot_with(red.0, || Some(bytes)).unwrap();
        let restored = Cursor(saved.1.as_ref().unwrap().load(), None);
        for step in [0, 7, 23, STEPS - 1] {
            assert_eq!(
                Outline::raster(red.0, step).unwrap(),
                Outline::raster(restored.0, step).unwrap()
            );
        }
    }

    #[test]
    fn cached_working_ani_loads_and_animates() {
        let path = std::env::temp_dir().join(format!("inputtip-working-{}.ani", std::process::id()));
        std::fs::write(&path, tinted_ani(0).unwrap()).unwrap();
        let handle = super::super::load_cursor_file(&path);
        let _ = std::fs::remove_file(&path);
        assert!(!handle.is_null());
        let cursor = Cursor(handle, None);
        assert_ne!(Outline::raster(cursor.0, 0), Outline::raster(cursor.0, 12));
        assert!(Outline::raster(cursor.0, STEPS - 1).is_some());
    }
}
