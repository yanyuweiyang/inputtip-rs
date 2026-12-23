//! The backup outlives the renderer. The guard performs each system-slot write,
//! so EOF cannot arrive between a successful write and recording its ownership.
use super::{Cursor, Outline, Role, launch::Worker, working};
use std::{
    collections::HashMap,
    io::{self, PipeReader, Read, Write},
    ptr::null_mut,
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::*,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

const ROLES: [SYSTEM_CURSOR_ID; 12] = [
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
    OCR_UP,
];
const PULSE_SLOT: usize = ROLES.len() - 1;
const RESTORE: u8 = 254;
const FORGET: u8 = 255;

pub(super) struct Guard {
    worker: Option<Worker>,
    reply: PipeReader,
    mask: u16,
}
impl Guard {
    pub(super) fn start() -> io::Result<Self> {
        let (worker, mut reply) = Worker::scheme_guard()?;
        let mut ready = [0u8; 2];
        reply.read_exact(&mut ready)?;
        Ok(Self {
            worker: Some(worker),
            reply,
            mask: u16::from_le_bytes(ready),
        })
    }
    pub(super) fn has(&self, id: SYSTEM_CURSOR_ID) -> bool {
        ROLES
            .iter()
            .position(|&r| r == id)
            .is_some_and(|i| self.mask & (1u16 << i) != 0)
    }
    fn request(&mut self, cmd: [u8; 4]) -> bool {
        let mut ack = [0];
        self.worker
            .as_mut()
            .is_some_and(|w| w.input.write_all(&cmd).is_ok())
            && self.reply.read_exact(&mut ack).is_ok()
            && ack == [1]
    }
    pub(super) fn install(&mut self, id: SYSTEM_CURSOR_ID, style: u8) -> bool {
        let Some(i) = ROLES.iter().position(|&r| r == id) else {
            return false;
        };
        self.request([i as u8, style, i as u8, 0])
    }
    pub(super) fn install_pulse(&mut self, source: SYSTEM_CURSOR_ID, style: u8) -> bool {
        let Some(src_idx) = ROLES[..PULSE_SLOT].iter().position(|&r| r == source) else {
            return false;
        };
        self.request([PULSE_SLOT as u8, style, src_idx as u8, 0])
    }
    pub(super) fn restore(&mut self) -> bool {
        self.request([RESTORE, 0, 0, 0])
    }
    pub(super) fn forget(&mut self) {
        self.request([FORGET, 0, 0, 0]);
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.close_and_wait();
        }
    }
}

struct Slot {
    id: SYSTEM_CURSOR_ID,
    original: Cursor,
    from_scheme: bool,
    images: HashMap<(SYSTEM_CURSOR_ID, u8), Cursor>,
    changed: bool,
    installed: Option<[u32; 24 * 24]>,
}
impl Slot {
    fn pixels(&self) -> Option<[u32; 24 * 24]> {
        Outline::raster(
            unsafe { LoadCursorW(null_mut(), self.id as usize as *const u16) },
            0,
        )
    }
    fn set(&mut self, source_id: SYSTEM_CURSOR_ID, style: u8) -> bool {
        let image = match self.images.entry((source_id, style)) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let next = match style {
                    1..=3 => Role::system_image(source_id, usize::from(style - 1)),
                    _ => None,
                };
                let Some(next) = next else {
                    return false;
                };
                e.insert(next)
            }
        };
        if !image.install(self.id) {
            return false;
        }
        self.changed = true;
        self.installed = self.pixels();
        true
    }
    fn was_replaced(&self) -> bool {
        self.installed
            .zip(self.pixels())
            .is_some_and(|(known, live)| known != live)
    }
    fn restore(&mut self) -> bool {
        if !self.changed {
            return true;
        }
        // A user's newly loaded theme takes precedence over this lease.
        if self.was_replaced() || self.original.install(self.id) {
            self.changed = false;
            return true;
        }
        false
    }
}

fn restore_all(slots: &mut [Option<Slot>]) -> bool {
    if slots.iter().flatten().all(|s| !s.changed) {
        return true;
    }
    let use_spi = slots
        .iter()
        .flatten()
        .filter(|s| s.changed)
        .all(|s| s.from_scheme && !s.was_replaced());
    if use_spi && unsafe { SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0) } != 0 {
        for s in slots.iter_mut().flatten() {
            s.changed = false;
        }
        return true;
    }
    let mut ok = true;
    for s in slots.iter_mut().flatten() {
        ok &= s.restore();
    }
    ok
}

fn supervise() -> io::Result<()> {
    if super::has_orphaned_managed_cursors() {
        unsafe {
            SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0);
        }
    }
    let mut slots = ROLES.map(|id| {
        let shared = unsafe { LoadCursorW(null_mut(), id as usize as *const u16) };
        let from_scheme = working::matches_configured(shared, id);
        working::snapshot(shared, id).map(|original| Slot {
            id,
            original,
            from_scheme,
            images: HashMap::new(),
            changed: false,
            installed: None,
        })
    });
    let mask = slots
        .iter()
        .enumerate()
        .fold(0u16, |m, (i, s)| m | (u16::from(s.is_some()) << i));
    let mut reply = io::stdout().lock();
    let mut input = io::stdin().lock();
    reply.write_all(&mask.to_le_bytes())?;
    reply.flush()?;
    let mut cmd = [0; 4];
    while input.read_exact(&mut cmd).is_ok() {
        let ok = match cmd[0] {
            RESTORE => restore_all(&mut slots),
            FORGET => {
                for s in slots.iter_mut().flatten() {
                    s.changed = false;
                }
                true
            }
            i => {
                if let Some(source_id) = ROLES
                    .get(cmd[2] as usize)
                    .copied()
                    .or_else(|| ROLES.get(i as usize).copied())
                {
                    slots
                        .get_mut(i as usize)
                        .and_then(Option::as_mut)
                        .is_some_and(|s| s.set(source_id, cmd[1]))
                } else {
                    false
                }
            }
        };
        if reply
            .write_all(&[u8::from(ok)])
            .and_then(|_| reply.flush())
            .is_err()
        {
            break;
        }
    }
    restore_all(&mut slots);
    Ok(())
}

pub(crate) fn scheme_guard() {
    // A new renderer may start while its predecessor's guard is handling EOF.
    // Serialize restoration and snapshotting independently of the renderer mutex.
    unsafe {
        let lock = CreateMutexW(null_mut(), 0, w!("Local\\InputTipRust.SchemeRecovery.v1"));
        if lock.is_null() {
            return;
        }
        if matches!(
            WaitForSingleObject(lock, 3000),
            WAIT_OBJECT_0 | WAIT_ABANDONED
        ) {
            let _ = supervise();
            ReleaseMutex(lock);
        }
        CloseHandle(lock);
    }
}
