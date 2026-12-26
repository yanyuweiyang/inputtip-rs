use std::{
    io,
    mem::size_of,
    ptr::null_mut,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use windows_sys::{
    Win32::{
        Foundation::HWND,
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
        UI::{
            Input::{Ime::ImmGetDefaultIMEWnd, KeyboardAndMouse::GetKeyboardLayout},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Unknown,
    Cn,
    En,
    Caps,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Punctuation {
    #[default]
    None,
    Full,
    Half,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cn => "中",
            Self::En => "EN",
            Self::Caps => "⇧A",
            Self::Unknown => "?",
        }
    }
}

// An HWND can host many virtual editors; epoch also distinguishes accessibility focus changes.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Focus {
    pub foreground: usize,
    pub control: usize,
    pub epoch: u64,
}

impl Focus {
    pub fn capture(window: HWND, epoch: u64) -> Self {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            if !window.is_null() {
                let thread = GetWindowThreadProcessId(window, null_mut());
                if thread != 0 {
                    GetGUIThreadInfo(thread, &mut info);
                }
            }
        }
        Self {
            foreground: window as usize,
            control: info.hwndFocus as usize,
            epoch,
        }
    }

    pub fn input(self) -> HWND {
        (if self.control != 0 {
            self.control
        } else {
            self.foreground
        }) as HWND
    }

    pub fn same_windows(self, other: Self) -> bool {
        (self.foreground, self.control) == (other.foreground, other.control)
    }
}

// A slow accessibility provider must never delay sampling the IME. Each worker holds at most
// one pending request and one completed result, even when the provider is blocked.
pub struct Sampler<I, O> {
    input: Arc<Mutex<Option<I>>>,
    pulse: mpsc::SyncSender<()>,
    result: Arc<Mutex<Option<O>>>,
}

impl<I: Send + 'static, O: Send + 'static> Sampler<I, O> {
    pub fn new<F: FnMut(I) -> O + 'static>(
        name: &'static str,
        window: HWND,
        message: u32,
        init: impl FnOnce() -> F + Send + 'static,
    ) -> io::Result<Self> {
        let target = window as usize;
        let (pulse, wake) = mpsc::sync_channel(1);
        let input = Arc::new(Mutex::new(None));
        let result = Arc::new(Mutex::new(None));
        let pending = input.clone();
        let out = result.clone();
        thread::Builder::new().name(name.into()).spawn(move || {
            let mut read = init();
            while wake.recv().is_ok() {
                let Some(request) = pending.lock().unwrap().take() else {
                    continue;
                };
                let value = read(request);
                *out.lock().unwrap() = Some(value);
                if unsafe { PostMessageW(target as HWND, message, 0, 0) } == 0 {
                    break;
                }
            }
        })?;
        Ok(Self {
            input,
            pulse,
            result,
        })
    }

    pub fn request(&self, request: I) {
        self.request_merging(request, |_, _| {});
    }

    pub fn request_merging(&self, mut request: I, merge: impl FnOnce(I, &mut I)) {
        let mut input = self.input.lock().unwrap();
        if let Some(previous) = input.take() {
            merge(previous, &mut request);
        }
        *input = Some(request);
        drop(input);
        let _ = self.pulse.try_send(());
    }

    pub fn take(&self) -> Option<O> {
        self.result.lock().unwrap().take()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ImeTarget {
    focus: usize,
    layout: usize,
    ime_window: usize,
}

struct ClosedObservation {
    target: ImeTarget,
    saw_latin: bool,
    native_since: Option<Instant>,
    uses_conversion: bool,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Reading {
    pub mode: Mode,
    pub unreadable: bool,
    pub punctuation: Punctuation,
    pub punctuation_reliable: bool,
}

impl Reading {
    pub fn confirmed_mode(self) -> Mode {
        if self.unreadable {
            Mode::Unknown
        } else {
            self.mode
        }
    }

    pub fn confirmed_punctuation(self) -> Punctuation {
        if self.unreadable || !self.punctuation_reliable {
            Punctuation::None
        } else {
            self.punctuation
        }
    }

    pub fn raw_punctuation(self) -> Punctuation {
        if self.unreadable {
            Punctuation::None
        } else {
            self.punctuation
        }
    }

    pub fn source(self) -> &'static str {
        match (self.mode, self.unreadable) {
            (Mode::Unknown, _) => "unknown",
            (_, true) => "remembered",
            (_, false) => "confirmed",
        }
    }
}

struct TipCache {
    lang_id: u16,
    clsid: Option<String>,
    checked_at: Instant,
}

#[derive(Default)]
pub struct ModeReader {
    closed: Vec<ClosedObservation>,
    pid_modes: Vec<(u32, Mode)>,
    tip_cache: Option<TipCache>,
}

const MAX_CACHE_ENTRIES: usize = 32;
const TIP_CACHE_TTL: Duration = Duration::from_millis(250);
// WeType (微信输入法) stores cn/en punctuation internally in wetype_server without syncing
// IME_CMODE_SYMBOL (0x0400) to Windows' IMC_GETCONVERSIONMODE or TSF Language Bar.
const WETYPE_CLSID: &str = "{86598fb9-66a2-463e-b9c2-aeb906d477ad}";

pub fn supports_punctuation_flags(tip_clsid: Option<&str>) -> bool {
    !tip_clsid.is_some_and(|id| id.trim().eq_ignore_ascii_case(WETYPE_CLSID))
}

fn query_active_tip_clsid(lang_id: u16) -> Option<String> {
    let subkey: Vec<u16> = format!(
        "Software\\Microsoft\\CTF\\Assemblies\\0x{:08X}\\{{34745C63-B2F0-4784-8B67-5E12C8701A31}}\0",
        lang_id
    )
    .encode_utf16()
    .collect();
    let mut buf = [0u16; 64];
    let mut bytes = (buf.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            w!("Default"),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 || bytes < 2 {
        return None;
    }
    let len = (bytes as usize / size_of::<u16>()).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..len])
        .trim_end_matches('\0')
        .trim()
        .to_ascii_lowercase();
    (!text.is_empty()).then_some(text)
}

impl ModeReader {
    fn active_tip_clsid(&mut self, lang_id: u16, now: Instant) -> Option<&str> {
        let stale = self.tip_cache.as_ref().is_none_or(|c| {
            c.lang_id != lang_id || now.saturating_duration_since(c.checked_at) >= TIP_CACHE_TTL
        });
        if stale {
            self.tip_cache = Some(TipCache {
                lang_id,
                clsid: query_active_tip_clsid(lang_id),
                checked_at: now,
            });
        }
        self.tip_cache.as_ref().and_then(|c| c.clsid.as_deref())
    }

    fn remember_pid(&mut self, pid: u32, mode: Mode) {
        if pid == 0 || !matches!(mode, Mode::Cn | Mode::En) {
            return;
        }
        if let Some(pos) = self.pid_modes.iter().position(|&(p, _)| p == pid) {
            self.pid_modes.remove(pos);
        }
        self.pid_modes.push((pid, mode));
        if self.pid_modes.len() > MAX_CACHE_ENTRIES {
            self.pid_modes.remove(0);
        }
    }

    fn recall_pid(&self, pid: u32) -> Option<Mode> {
        self.pid_modes
            .iter()
            .rev()
            .find(|&&(p, _)| p == pid)
            .map(|&(_, m)| m)
    }

    fn chinese(
        &mut self,
        target: ImeTarget,
        opened: Option<usize>,
        conversion: Option<usize>,
        now: Instant,
    ) -> Mode {
        let conventional = chinese_mode(opened, conversion);
        let (Some(0), Some(flags)) = (opened, conversion) else {
            self.closed.retain(|s| s.target != target);
            return conventional;
        };
        // Some IME proxy windows keep IMC_GETOPENSTATUS at zero while the real input
        // context changes mode. A *static* native bit is also normal after closing an IME.
        // Only trust it after a Latin -> native transition confirmed on the same target.
        let pos = if let Some(existing) = self.closed.iter().position(|s| s.target == target) {
            existing
        } else {
            if self.closed.len() >= MAX_CACHE_ENTRIES {
                self.closed.remove(0);
            }
            self.closed.push(ClosedObservation {
                target,
                saw_latin: false,
                native_since: None,
                uses_conversion: false,
            });
            self.closed.len() - 1
        };
        let mut entry = self.closed.remove(pos);
        let mode = if flags & 1 == 0 {
            entry.saw_latin = true;
            entry.native_since = None;
            Mode::En
        } else {
            if entry.saw_latin && !entry.uses_conversion {
                let first = *entry.native_since.get_or_insert(now);
                entry.uses_conversion =
                    now.saturating_duration_since(first) >= Duration::from_millis(24);
            }
            if entry.uses_conversion {
                Mode::Cn
            } else {
                Mode::En
            }
        };
        self.closed.push(entry);
        mode
    }

    pub fn read_focus(&mut self, focus: Focus, caps: bool) -> Reading {
        self.read_target(focus.input(), focus.foreground as HWND, caps)
    }

    pub fn read_status(&mut self, focus: HWND, caps: bool) -> Reading {
        self.read_target(focus, null_mut(), caps)
    }

    fn read_target(&mut self, focus: HWND, fallback: HWND, caps: bool) -> Reading {
        let primary = if !focus.is_null() { focus } else { fallback };
        if primary.is_null() {
            return Reading {
                mode: Mode::Unknown,
                unreadable: true,
                punctuation: Punctuation::None,
                punctuation_reliable: false,
            };
        }
        unsafe {
            let mut pid = 0u32;
            let thread = GetWindowThreadProcessId(primary, &mut pid);
            let layout = if thread == 0 {
                0
            } else {
                GetKeyboardLayout(thread) as usize
            };
            let language = layout & 0x3ff;
            let mut ime = if language == 0x04 {
                ImmGetDefaultIMEWnd(primary)
            } else {
                null_mut()
            };
            let mut ime_hwnd = primary;
            let (mode, opened, conversion) = if language != 0x04 {
                let mode = if language == 0x09 {
                    Mode::En
                } else {
                    Mode::Unknown
                };
                (mode, None, None)
            } else {
                let mut opened = if ime.is_null() {
                    None
                } else {
                    ime_value(ime, 5) // IMC_GETOPENSTATUS
                };
                let mut conversion = if ime.is_null() {
                    None
                } else {
                    ime_value(ime, 1) // IMC_GETCONVERSIONMODE
                };
                // UWP/WinUI3 CoreWindow children may not answer WM_IME_CONTROL; retry top-level fallback.
                if opened.is_none()
                    && conversion.is_none()
                    && !fallback.is_null()
                    && fallback != primary
                {
                    let alt_ime = ImmGetDefaultIMEWnd(fallback);
                    if !alt_ime.is_null() {
                        let alt_open = ime_value(alt_ime, 5);
                        let alt_conv = ime_value(alt_ime, 1);
                        if alt_open.is_some() || alt_conv.is_some() {
                            ime = alt_ime;
                            ime_hwnd = fallback;
                            opened = alt_open;
                            conversion = alt_conv;
                        }
                    }
                }
                if ime.is_null() {
                    (Mode::Unknown, None, None)
                } else {
                    let target = ImeTarget {
                        focus: ime_hwnd as usize,
                        layout,
                        ime_window: ime as usize,
                    };
                    (
                        self.chinese(target, opened, conversion, Instant::now()),
                        opened,
                        conversion,
                    )
                }
            };
            let unreadable = is_unreadable(caps, language, !ime.is_null(), opened, conversion);
            if !caps && !unreadable && matches!(mode, Mode::Cn | Mode::En) && pid != 0 {
                self.remember_pid(pid, mode);
            }
            if !caps
                && unreadable
                && language == 0x04
                && pid != 0
                && let Some(remembered) = self.recall_pid(pid)
            {
                return Reading {
                    mode: remembered,
                    unreadable: true,
                    punctuation: Punctuation::None,
                    punctuation_reliable: false,
                };
            }
            let punctuation = if unreadable {
                Punctuation::None
            } else {
                punctuation_mode(caps, language, mode, opened, conversion)
            };
            let punctuation_reliable = !unreadable
                && punctuation != Punctuation::None
                && (language != 0x04
                    || supports_punctuation_flags(
                        self.active_tip_clsid((layout & 0xffff) as u16, Instant::now()),
                    ));
            Reading {
                mode: if caps { Mode::Caps } else { mode },
                unreadable,
                punctuation,
                punctuation_reliable,
            }
        }
    }

    #[allow(dead_code)]
    pub fn read(&mut self, focus: HWND, caps: bool) -> Mode {
        self.read_status(focus, caps).mode
    }
}

fn is_unreadable(
    caps: bool,
    language: usize,
    ime_present: bool,
    opened: Option<usize>,
    conversion: Option<usize>,
) -> bool {
    !caps
        && (language == 0
            || (language == 0x04 && (!ime_present || (opened.is_none() && conversion.is_none()))))
}

fn conversion_for(flags: usize, target: Mode) -> usize {
    (flags & !1) | usize::from(target == Mode::Cn)
}

pub fn apply_ime_mode(focus: Focus, target: Mode) -> bool {
    if !matches!(target, Mode::Cn | Mode::En) || focus.input().is_null() {
        return false;
    }
    unsafe {
        let current = || focus.same_windows(Focus::capture(GetForegroundWindow(), focus.epoch));
        if !current() {
            return false;
        }
        let thread = GetWindowThreadProcessId(focus.input(), null_mut());
        if thread == 0 || (GetKeyboardLayout(thread) as usize & 0x3ff) != 0x04 {
            return false;
        }
        let mut ime = ImmGetDefaultIMEWnd(focus.input());
        if ime.is_null() {
            ime = ImmGetDefaultIMEWnd(focus.foreground as HWND);
        }
        if ime.is_null() {
            return false;
        }
        let set = |command, value| current() && ime_command(ime, command, value).is_some();
        let open = usize::from(target == Mode::Cn);
        // Open before accessing conversion flags; close after updating them.
        if open == 1 && ime_value(ime, 5).is_some_and(|v| v != 1) && !set(6, 1) {
            return false;
        }
        if let Some(flags) = ime_value(ime, 1) {
            let desired = conversion_for(flags, target);
            if flags != desired && !set(2, desired as isize) {
                return false;
            }
        }
        if open == 0 && ime_value(ime, 5).is_some_and(|v| v != 0) && !set(6, 0) {
            return false;
        }
        let opened = ime_value(ime, 5);
        let conversion = ime_value(ime, 1);
        current() && chinese_mode(opened, conversion) == target
    }
}

fn ime_value(ime: HWND, command: usize) -> Option<usize> {
    ime_command(ime, command, 0)
}

fn ime_command(ime: HWND, command: usize, value: isize) -> Option<usize> {
    let mut result = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            ime,
            WM_IME_CONTROL,
            command,
            value,
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            35,
            &mut result,
        )
    };
    (ok != 0 && result != usize::MAX).then_some(result)
}

fn chinese_mode(opened: Option<usize>, conversion: Option<usize>) -> Mode {
    if opened == Some(0) {
        return Mode::En;
    }
    match conversion {
        Some(flags) if flags & 1 != 0 => Mode::Cn,
        Some(_) => Mode::En,
        None if opened.is_some() => Mode::Cn,
        None => Mode::Unknown,
    }
}

pub fn punctuation_mode(
    caps: bool,
    language: usize,
    mode: Mode,
    opened: Option<usize>,
    conversion: Option<usize>,
) -> Punctuation {
    const IME_CMODE_FULLSHAPE: usize = 0x0008;
    const IME_CMODE_SYMBOL: usize = 0x0400;
    if caps || mode == Mode::Unknown {
        return Punctuation::None;
    }
    if language != 0x04 {
        return (mode == Mode::En)
            .then_some(Punctuation::Half)
            .unwrap_or_default();
    }
    match mode {
        Mode::Cn => match conversion {
            Some(flags) if flags & (IME_CMODE_SYMBOL | IME_CMODE_FULLSHAPE) != 0 => {
                Punctuation::Full
            }
            Some(_) => Punctuation::Half,
            None => Punctuation::None,
        },
        Mode::En => {
            if opened != Some(0) && conversion.is_some_and(|flags| flags & IME_CMODE_FULLSHAPE != 0)
            {
                Punctuation::Full
            } else {
                Punctuation::Half
            }
        }
        _ => Punctuation::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conversion_preserves_other_flags_and_cached_mode_is_unconfirmed() {
        assert_eq!(conversion_for(0x408, Mode::Cn), 0x409);
        assert_eq!(conversion_for(0x409, Mode::En), 0x408);
        let cached = Reading {
            mode: Mode::En,
            unreadable: true,
            punctuation: Punctuation::Full,
            punctuation_reliable: true,
        };
        assert_eq!(cached.confirmed_mode(), Mode::Unknown);
        assert_eq!(cached.confirmed_punctuation(), Punctuation::None);
        assert_eq!(cached.raw_punctuation(), Punctuation::None);
        let wetype = Reading {
            mode: Mode::Cn,
            unreadable: false,
            punctuation: Punctuation::Half,
            punctuation_reliable: false,
        };
        assert_eq!(wetype.confirmed_punctuation(), Punctuation::None);
        assert_eq!(wetype.raw_punctuation(), Punctuation::Half);
        assert!(!supports_punctuation_flags(Some(
            "{86598FB9-66A2-463E-B9C2-AEB906D477AD}"
        )));
        assert!(supports_punctuation_flags(Some(
            "{81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E}"
        )));
        assert!(supports_punctuation_flags(None));
        assert_eq!(cached.source(), "remembered");
    }

    #[test]
    fn punctuation_modes_cover_ime_flags_layouts_and_overrides() {
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::Cn, Some(1), Some(0x401)),
            Punctuation::Full
        );
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::Cn, Some(1), Some(0x009)),
            Punctuation::Full
        );
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::Cn, Some(1), Some(0x001)),
            Punctuation::Half
        );
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::En, Some(0), Some(0x009)),
            Punctuation::Half
        );
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::En, Some(1), Some(0x008)),
            Punctuation::Full
        );
        assert_eq!(
            punctuation_mode(false, 0x09, Mode::En, None, None),
            Punctuation::Half
        );
        assert_eq!(
            punctuation_mode(true, 0x04, Mode::Cn, Some(1), Some(0x401)),
            Punctuation::None
        );
        assert_eq!(
            punctuation_mode(false, 0x04, Mode::Unknown, None, None),
            Punctuation::None
        );
    }

    #[test]
    fn native_bit_switches_before_a_reported_closed_ime_is_activated() {
        let mut reader = ModeReader::default();
        let target = ImeTarget {
            focus: 20,
            layout: 0x804,
            ime_window: 40,
        };
        let start = Instant::now();
        let mut read = |ms, open, bits| {
            reader.chinese(
                target,
                Some(open),
                Some(bits),
                start + std::time::Duration::from_millis(ms),
            )
        };
        assert_eq!(read(0, 0, 0), Mode::En);
        read(30, 0, 1);
        assert_eq!(
            read(70, 0, 1),
            Mode::Cn,
            "the conversion bit changed while the open flag stayed zero"
        );
        assert_eq!(read(90, 0, 0), Mode::En);
        assert_eq!(read(110, 0, 1), Mode::Cn);
        // A genuine subsequent open/close resets the evidence. A retained native bit
        // with no new transition must not make an explicitly closed IME Chinese.
        assert_eq!(read(140, 1, 1), Mode::Cn);
        assert_eq!(read(170, 0, 1), Mode::En);
        assert_eq!(read(360, 0, 1), Mode::En);
        assert_eq!(
            reader.chinese(
                ImeTarget {
                    focus: 21,
                    ..target
                },
                Some(0),
                Some(1),
                start
            ),
            Mode::En
        );
    }

    #[test]
    fn distinguish_chinese_native_alphanumeric_closed_and_timeout() {
        assert_eq!(chinese_mode(Some(1), Some(1025)), Mode::Cn);
        assert_eq!(chinese_mode(Some(1), Some(0)), Mode::En);
        assert_eq!(chinese_mode(Some(0), Some(1025)), Mode::En);
        assert_eq!(chinese_mode(None, None), Mode::Unknown);
    }

    #[test]
    fn closed_observation_persists_per_target_across_window_switches() {
        let mut reader = ModeReader::default();
        let a = ImeTarget {
            focus: 20,
            layout: 0x804,
            ime_window: 40,
        };
        let b = ImeTarget {
            focus: 21,
            layout: 0x804,
            ime_window: 41,
        };
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(reader.chinese(a, Some(0), Some(0), at(0)), Mode::En);
        reader.chinese(a, Some(0), Some(1), at(30));
        assert_eq!(reader.chinese(a, Some(0), Some(1), at(70)), Mode::Cn);
        // Switching to a fresh target does not evict the learned state for target A.
        assert_eq!(reader.chinese(b, Some(0), Some(1), at(90)), Mode::En);
        assert_eq!(reader.chinese(a, Some(0), Some(1), at(110)), Mode::Cn);
    }

    #[test]
    fn pid_memory_recalls_last_confirmed_mode_and_bounds_cache() {
        let mut reader = ModeReader::default();
        reader.remember_pid(100, Mode::Cn);
        reader.remember_pid(101, Mode::En);
        assert_eq!(reader.recall_pid(100), Some(Mode::Cn));
        assert_eq!(reader.recall_pid(101), Some(Mode::En));
        for pid in 200..250 {
            reader.remember_pid(pid, Mode::En);
        }
        assert!(reader.pid_modes.len() <= MAX_CACHE_ENTRIES);
        assert_eq!(reader.recall_pid(100), None);
        assert_eq!(reader.recall_pid(249), Some(Mode::En));
    }

    #[test]
    fn unreadable_only_flags_blocked_chinese_layout_without_caps() {
        let mut reader = ModeReader::default();
        assert_eq!(
            reader.read_status(null_mut(), false),
            Reading {
                mode: Mode::Unknown,
                unreadable: true,
                punctuation: Punctuation::None,
                punctuation_reliable: false,
            }
        );
        assert!(is_unreadable(false, 0, false, None, None));
        assert!(is_unreadable(false, 0x04, false, None, None));
        assert!(is_unreadable(false, 0x04, true, None, None));
        assert!(!is_unreadable(false, 0x04, true, Some(0), None));
        assert!(!is_unreadable(false, 0x04, true, None, Some(1)));
        assert!(!is_unreadable(false, 0x09, false, None, None));
        assert!(!is_unreadable(false, 0x11, false, None, None));
        assert!(!is_unreadable(true, 0, false, None, None));
        assert!(!is_unreadable(true, 0x04, false, None, None));
        assert!(!is_unreadable(true, 0x04, true, None, None));
    }

    #[test]
    fn native_editor_keeps_badge_at_its_corner_during_caret_movement() {
        use crate::badge::Badge;
        use std::ptr::null;
        use windows_sys::{
            Win32::{
                Graphics::Gdi::UpdateWindow,
                System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
                UI::{
                    HiDpi::*,
                    Input::KeyboardAndMouse::{GetFocus, SetActiveWindow, SetFocus},
                },
            },
            core::w,
        };
        unsafe {
            let thread = GetCurrentThreadId();
            let original = GetThreadDesktop(thread);
            let name: Vec<_> = format!("InputTipTest-{}-{}\0", std::process::id(), thread)
                .encode_utf16()
                .collect();
            let desk = CreateDesktopW(name.as_ptr(), null(), null(), 0, 0x1ff, null());
            assert!(!desk.is_null());
            assert_ne!(SetThreadDesktop(desk), 0);
            let previous_dpi =
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let parent = CreateWindowExW(
                0,
                w!("STATIC"),
                w!("Fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                60,
                80,
                420,
                180,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            let edit = CreateWindowExW(
                0,
                w!("EDIT"),
                w!("Caret sample"),
                WS_CHILD | WS_VISIBLE,
                20,
                28,
                300,
                30,
                parent,
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!edit.is_null());
            SetActiveWindow(parent);
            SetFocus(edit);
            assert_ne!(CreateCaret(edit, null_mut(), 2, 18), 0);
            let mut badge = Badge::new().unwrap();
            let window = FindWindowW(w!("InputTipRust.Caret"), null());
            assert!(!window.is_null());
            let mut last = None;
            for (x, mode, tag) in [(8, Mode::Cn, 1), (40, Mode::En, 2), (82, Mode::Caps, 3)] {
                assert_ne!(SetCaretPos(x, 3), 0);
                let focus = Focus::capture(parent, 1);
                let Some(crate::editor::Field::At(b)) = crate::editor::native_field(focus) else {
                    panic!("missing focused editor");
                };
                badge.show(mode, Punctuation::None, b, edit);
                UpdateWindow(window);
                assert_ne!(IsWindowVisible(window), 0);
                assert_eq!(GetWindowLongPtrW(window, GWLP_USERDATA), tag);
                let mut rect = windows_sys::Win32::Foundation::RECT::default();
                GetWindowRect(window, &mut rect);
                assert!(
                    last.is_none_or(|old| (rect.left, rect.top) == old),
                    "badge followed the moving caret"
                );
                last = Some((rect.left, rect.top));
                assert_eq!(GetFocus(), edit);
                assert_eq!(
                    SendMessageW(window, WM_NCHITTEST, 0, 0),
                    HTTRANSPARENT as isize
                );
            }
            badge.hide();
            assert_eq!(IsWindowVisible(window), 0);
            drop(badge);
            DestroyCaret();
            DestroyWindow(parent);
            SetThreadDpiAwarenessContext(previous_dpi);
            SetThreadDesktop(original);
            CloseDesktop(desk);
        }
    }
}
