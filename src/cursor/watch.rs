//! Supervise pure Windows hardware cursors without creating a visible overlay window.
use super::{Scheme, Session};
use std::{
    io::{self, Read},
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Controls::WM_MOUSELEAVE,
            HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
                MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
            },
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const COMMAND: u32 = WM_APP + 81;
const CURSOR_EVENT: u32 = WM_APP + 82;
const PULSE_CANCEL: u32 = WM_APP + 83;
const PULSE_REPLAY: u32 = WM_APP + 84;
const REPLAY_TAG: usize = 0x4954_5031; // "ITP1"
const WATCH: usize = 1;
const RETRY: usize = 2;
const PULSE: usize = 3;
const WATCH_MS: u32 = 160;
const RETRY_MS: u32 = 25;
const PULSE_MS: u32 = 70;
const RETRY_WINDOW: Duration = Duration::from_millis(600);

static NOTIFY: AtomicUsize = AtomicUsize::new(0);
static CURSOR_QUEUED: AtomicBool = AtomicBool::new(false);
static PULSE_HWND: AtomicUsize = AtomicUsize::new(0);
static PULSE_ACTIVE: AtomicBool = AtomicBool::new(false);
static PULSE_X: AtomicI32 = AtomicI32::new(0);
static PULSE_Y: AtomicI32 = AtomicI32::new(0);
static REPLAY_PENDING: AtomicU32 = AtomicU32::new(0);

fn down_replay_info(msg: u32, raw_data: u32) -> Option<(u32, u32, u32)> {
    match msg {
        WM_LBUTTONDOWN => Some((MOUSEEVENTF_LEFTDOWN, 0, 1)),
        WM_RBUTTONDOWN => Some((MOUSEEVENTF_RIGHTDOWN, 0, 2)),
        WM_MBUTTONDOWN => Some((MOUSEEVENTF_MIDDLEDOWN, 0, 4)),
        WM_XBUTTONDOWN => {
            let x = raw_data >> 16;
            let bit = if x == 2 { 16 } else { 8 };
            Some((MOUSEEVENTF_XDOWN, x, bit))
        }
        WM_MOUSEWHEEL => Some((MOUSEEVENTF_WHEEL, ((raw_data >> 16) as i16 as i32) as u32, 0)),
        WM_MOUSEHWHEEL => Some((
            MOUSEEVENTF_HWHEEL,
            ((raw_data >> 16) as i16 as i32) as u32,
            0,
        )),
        _ => None,
    }
}

fn up_replay_info(msg: u32, raw_data: u32) -> Option<(u32, u32, u32)> {
    match msg {
        WM_LBUTTONUP => Some((MOUSEEVENTF_LEFTUP, 0, 1)),
        WM_RBUTTONUP => Some((MOUSEEVENTF_RIGHTUP, 0, 2)),
        WM_MBUTTONUP => Some((MOUSEEVENTF_MIDDLEUP, 0, 4)),
        WM_XBUTTONUP => {
            let x = raw_data >> 16;
            let bit = if x == 2 { 16 } else { 8 };
            Some((MOUSEEVENTF_XUP, x, bit))
        }
        _ => None,
    }
}

unsafe fn hide_pulse_window(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                -32000,
                -32000,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
}

unsafe extern "system" fn pulse_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SETCURSOR => {
                SetCursor(LoadCursorW(null_mut(), IDC_UPARROW));
                1
            }
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_NCHITTEST => {
                if PULSE_ACTIVE.load(Ordering::Relaxed) {
                    HTCLIENT as LRESULT
                } else {
                    HTTRANSPARENT as LRESULT
                }
            }
            WM_ERASEBKGND => 1,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK
            | WM_RBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL | WM_MOUSELEAVE => {
                PULSE_ACTIVE.store(false, Ordering::Relaxed);
                hide_pulse_window(hwnd);
                let notify = NOTIFY.load(Ordering::Relaxed) as HWND;
                if !notify.is_null() {
                    PostMessageW(notify, PULSE_CANCEL, 0, 0);
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe extern "system" fn mouse_ll_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && lp != 0 {
            let ms = *(lp as *const MSLLHOOKSTRUCT);
            if ms.dwExtraInfo == REPLAY_TAG {
                if let Some((_, _, bit)) = down_replay_info(wp as u32, ms.mouseData)
                    && bit != 0
                {
                    REPLAY_PENDING.fetch_and(!bit, Ordering::Relaxed);
                    let notify = NOTIFY.load(Ordering::Relaxed) as HWND;
                    if !notify.is_null() {
                        PostMessageW(notify, PULSE_CANCEL, 0, 0);
                    }
                }
                return CallNextHookEx(null_mut(), code, wp, lp);
            }
            let msg = wp as u32;
            let notify = NOTIFY.load(Ordering::Relaxed) as HWND;
            if PULSE_ACTIVE.load(Ordering::Relaxed) {
                if let Some((flags, data, bit)) = down_replay_info(msg, ms.mouseData) {
                    PULSE_ACTIVE.store(false, Ordering::Relaxed);
                    if bit != 0 {
                        REPLAY_PENDING.fetch_or(bit, Ordering::Relaxed);
                    }
                    if !notify.is_null() {
                        PostMessageW(notify, PULSE_REPLAY, flags as usize, data as isize);
                        PostMessageW(notify, PULSE_CANCEL, 0, 0);
                    }
                    return 1;
                }
                if msg == WM_MOUSEMOVE
                    && (ms.pt.x != PULSE_X.load(Ordering::Relaxed)
                        || ms.pt.y != PULSE_Y.load(Ordering::Relaxed))
                {
                    PULSE_ACTIVE.store(false, Ordering::Relaxed);
                    if !notify.is_null() {
                        PostMessageW(notify, PULSE_CANCEL, 0, 0);
                    }
                }
            } else if let Some((up_flags, up_data, bit)) = up_replay_info(msg, ms.mouseData)
                && (REPLAY_PENDING.load(Ordering::Relaxed) & bit) != 0
            {
                if !notify.is_null() {
                    PostMessageW(notify, PULSE_REPLAY, up_flags as usize, up_data as isize);
                    PostMessageW(notify, PULSE_CANCEL, 0, 0);
                }
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, wp, lp)
    }
}

unsafe extern "system" fn cursor_event(
    _: HWINEVENTHOOK,
    event: u32,
    _: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_CURSOR
        || !matches!(
            event,
            EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_NAMECHANGE
        )
    {
        return;
    }
    let hwnd = NOTIFY.load(Ordering::Relaxed) as HWND;
    if hwnd.is_null() {
        return;
    }
    if !CURSOR_QUEUED.swap(true, Ordering::Relaxed)
        && unsafe { PostMessageW(hwnd, CURSOR_EVENT, 0, 0) } == 0
    {
        CURSOR_QUEUED.store(false, Ordering::Relaxed);
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_QUERYENDSESSION => 1,
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            WM_ENDSESSION if wp != 0 => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct Watcher {
    hwnd: HWND,
    pulse_hwnd: HWND,
    mouse_hook: HHOOK,
    pulse_active: bool,
    pulse_enabled: bool,
    hooks: Vec<HWINEVENTHOOK>,
    watching: bool,
    retrying: bool,
    retry_until: Option<Instant>,
    pending_pulse: Option<(usize, Instant)>,
    inspected: Option<(usize, Option<usize>, Option<usize>)>,
}

impl Watcher {
    fn new(pulse_enabled: bool) -> io::Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(null());
            let name = w!("InputTipRust.PointerWatch");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                name,
                w!(""),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error());
            }
            let pulse_name = w!("InputTipRust.CursorPulse");
            let pulse_wc = WNDCLASSW {
                lpfnWndProc: Some(pulse_proc),
                hInstance: instance,
                lpszClassName: pulse_name,
                ..Default::default()
            };
            RegisterClassW(&pulse_wc);
            let pulse_hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                pulse_name,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if pulse_hwnd.is_null() {
                let err = io::Error::last_os_error();
                DestroyWindow(hwnd);
                return Err(err);
            }
            SetLayeredWindowAttributes(pulse_hwnd, 0, 1, LWA_ALPHA);
            NOTIFY.store(hwnd as usize, Ordering::Relaxed);
            PULSE_HWND.store(pulse_hwnd as usize, Ordering::Relaxed);
            PULSE_ACTIVE.store(false, Ordering::Relaxed);
            CURSOR_QUEUED.store(false, Ordering::Relaxed);
            let mut hooks = Vec::new();
            for event in [
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_HIDE,
                EVENT_OBJECT_NAMECHANGE,
            ] {
                let hook = SetWinEventHook(
                    event,
                    event,
                    null_mut(),
                    Some(cursor_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if !hook.is_null() {
                    hooks.push(hook);
                }
            }
            Ok(Self {
                hwnd,
                pulse_hwnd,
                mouse_hook: null_mut(),
                pulse_active: false,
                pulse_enabled,
                hooks,
                watching: false,
                retrying: false,
                retry_until: None,
                pending_pulse: None,
                inspected: None,
            })
        }
    }

    fn set_watching(&mut self, active: bool) {
        if active == self.watching {
            return;
        }
        unsafe {
            if active {
                if SetTimer(self.hwnd, WATCH, WATCH_MS, None) != 0 {
                    self.watching = true;
                }
            } else {
                KillTimer(self.hwnd, WATCH);
                self.watching = false;
            }
        }
    }

    fn set_retrying(&mut self, retry: bool, now: Instant) {
        unsafe {
            if retry {
                self.retry_until.get_or_insert(now + RETRY_WINDOW);
                if !self.retrying && SetTimer(self.hwnd, RETRY, RETRY_MS, None) != 0 {
                    self.retrying = true;
                }
            } else {
                if self.retrying {
                    KillTimer(self.hwnd, RETRY);
                    self.retrying = false;
                }
                self.retry_until = None;
            }
        }
    }

    fn start_pulse(&mut self, pt: POINT) -> bool {
        self.finish_pulse();
        REPLAY_PENDING.store(0, Ordering::Relaxed);
        unsafe {
            let hook = SetWindowsHookExW(
                WH_MOUSE_LL,
                Some(mouse_ll_proc),
                GetModuleHandleW(null()),
                0,
            );
            if hook.is_null() {
                return false;
            }
            self.mouse_hook = hook;
            PULSE_X.store(pt.x, Ordering::Relaxed);
            PULSE_Y.store(pt.y, Ordering::Relaxed);
            PULSE_ACTIVE.store(true, Ordering::Relaxed);
            self.pulse_active = true;
            SetWindowPos(
                self.pulse_hwnd,
                HWND_TOPMOST,
                pt.x,
                pt.y,
                1,
                1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            if WindowFromPoint(pt) != self.pulse_hwnd {
                self.finish_pulse();
                return false;
            }
            let up = LoadCursorW(null_mut(), IDC_UPARROW);
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut info) == 0 || info.flags != CURSOR_SHOWING || info.hCursor != up {
                let mut pos = POINT::default();
                if GetPhysicalCursorPos(&mut pos) != 0 && pos.x == pt.x && pos.y == pt.y {
                    SetPhysicalCursorPos(pt.x, pt.y);
                }
            }
            SetTimer(self.hwnd, PULSE, PULSE_MS, None);
            true
        }
    }

    fn finish_pulse(&mut self) {
        PULSE_ACTIVE.store(false, Ordering::Relaxed);
        unsafe {
            KillTimer(self.hwnd, PULSE);
            if self.pulse_active {
                hide_pulse_window(self.pulse_hwnd);
                self.pulse_active = false;
            }
            if !self.mouse_hook.is_null() {
                UnhookWindowsHookEx(self.mouse_hook);
                self.mouse_hook = null_mut();
                REPLAY_PENDING.store(0, Ordering::Relaxed);
            }
        }
    }

    fn stop_timers(&mut self) {
        self.set_watching(false);
        self.set_retrying(false, Instant::now());
        self.finish_pulse();
        self.pending_pulse = None;
        self.inspected = None;
    }

    fn classify(&mut self, scheme: &Scheme, handle: HCURSOR) -> (Option<usize>, Option<usize>) {
        let key = handle as usize;
        if let Some((cached, role, color)) = self.inspected
            && cached == key
        {
            return (role, color);
        }
        let role = scheme.role_of(handle);
        let color = super::cursor_color(handle);
        self.inspected = Some((key, role, color));
        (role, color)
    }

    fn sync_visible_cursor(
        &mut self,
        scheme: &mut Scheme,
        index: usize,
        mode_changed: bool,
    ) -> bool {
        unsafe {
            let _physical =
                crate::hover::DpiScope::enter(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut info) == 0
                || info.flags != CURSOR_SHOWING
                || info.hCursor.is_null()
            {
                self.finish_pulse();
                return true;
            }
            if self.pulse_active && !mode_changed {
                if PULSE_ACTIVE.load(Ordering::Relaxed)
                    && (Scheme::is_pulse_handle(info.hCursor)
                        || WindowFromPoint(info.ptScreenPos) == self.pulse_hwnd)
                {
                    return true;
                }
                self.finish_pulse();
            }
            if Scheme::is_pulse_handle(info.hCursor) {
                self.finish_pulse();
                crate::hover::reselect();
                let mut pos = POINT::default();
                if GetPhysicalCursorPos(&mut pos) != 0
                    && pos.x == info.ptScreenPos.x
                    && pos.y == info.ptScreenPos.y
                {
                    SetPhysicalCursorPos(pos.x, pos.y);
                }
                return true;
            }
            if let Some(role_idx) = scheme.shared_role(info.hCursor) {
                if !self.pulse_enabled {
                    if mode_changed {
                        crate::hover::reselect();
                    }
                    return true;
                }
                let now = Instant::now();
                let wants_pulse = mode_changed
                    || self
                        .pending_pulse
                        .is_some_and(|(idx, until)| idx == index && now < until);
                if wants_pulse {
                    if crate::hover::interacting_at(info.ptScreenPos) {
                        if mode_changed {
                            crate::hover::reselect();
                            self.pending_pulse = Some((index, now + RETRY_WINDOW));
                        }
                        return false;
                    }
                    if scheme.apply_pulse(role_idx, index) && self.start_pulse(info.ptScreenPos) {
                        self.pending_pulse = None;
                        return true;
                    }
                    self.pending_pulse = None;
                    if mode_changed {
                        crate::hover::reselect();
                    }
                    return true;
                }
                return true;
            }
            let (role, color) = self.classify(scheme, info.hCursor);
            let Some(mut role_idx) = role else {
                return true;
            };
            // On CursorBaseSize > 32, Windows only scales shared system slots, not private copies.
            if color == Some(index) && scheme.system_base <= 32 {
                return true;
            }
            if mode_changed {
                // Let cooperative clients refresh their private copy before overriding it.
                crate::hover::refresh(|h| scheme.manages(h));
                if GetCursorInfo(&mut info) == 0
                    || info.flags != CURSOR_SHOWING
                    || info.hCursor.is_null()
                    || scheme.shared_role(info.hCursor).is_some()
                {
                    return true;
                }
                let (next_role, next_color) = self.classify(scheme, info.hCursor);
                let Some(resolved) = next_role else {
                    return true;
                };
                if next_color == Some(index) && scheme.system_base <= 32 {
                    return true;
                }
                role_idx = resolved;
            }
            let display = LoadCursorW(null_mut(), scheme.roles[role_idx].id as usize as *const u16);
            let presented = crate::hover::present_private(info.hCursor, display);
            if presented {
                self.pending_pulse = None;
            }
            presented
        }
    }

    fn refresh(&mut self, scheme: &mut Scheme, mode: u8) -> bool {
        let now = Instant::now();
        self.finish_pulse();
        if mode == 0 {
            self.stop_timers();
            return crate::hover::refresh(|h| scheme.manages(h));
        }
        self.pending_pulse = None;
        self.set_watching(true);
        let done = self.sync_visible_cursor(scheme, usize::from(mode - 1), true);
        if done {
            self.set_retrying(false, now);
        } else {
            self.set_retrying(true, now);
        }
        true
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop_timers();
        NOTIFY.store(0, Ordering::Relaxed);
        PULSE_HWND.store(0, Ordering::Relaxed);
        unsafe {
            for hook in self.hooks.drain(..) {
                UnhookWinEvent(hook);
            }
            DestroyWindow(self.pulse_hwnd);
            DestroyWindow(self.hwnd);
        }
    }
}

pub(super) fn run(all_cursors: bool, initial_pulse: bool) -> bool {
    let Ok(mut watcher) = Watcher::new(initial_pulse) else {
        return false;
    };
    let hwnd = watcher.hwnd as usize;
    let (sender, commands) = mpsc::channel::<u8>();
    if std::thread::Builder::new()
        .name("cursor-commands".into())
        .spawn(move || {
            let mut pipe = io::stdin().lock();
            let mut buffer = [0u8; 32];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        for &byte in &buffer[..n] {
                            if sender.send(byte).is_err() {
                                return;
                            }
                        }
                        unsafe {
                            PostMessageW(hwnd as HWND, COMMAND, 0, 0);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            drop(sender);
            unsafe {
                PostMessageW(hwnd as HWND, COMMAND, 0, 0);
            }
        })
        .is_err()
    {
        return false;
    }

    let (replay_tx, replay_rx) = mpsc::channel::<(u32, u32)>();
    if std::thread::Builder::new()
        .name("cursor-replay".into())
        .spawn(move || {
            while let Ok((flags, data)) = replay_rx.recv() {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: data,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: REPLAY_TAG,
                        },
                    },
                };
                unsafe {
                    SendInput(1, &input, size_of::<INPUT>() as i32);
                }
            }
        })
        .is_err()
    {
        return false;
    }

    let mut state = Session::default();
    let mut msg = MSG::default();
    unsafe {
        'messages: while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.hwnd == watcher.hwnd {
                let now = Instant::now();
                let cursor_changed = msg.message == CURSOR_EVENT;
                if cursor_changed {
                    CURSOR_QUEUED.store(false, Ordering::Relaxed);
                }
                let watch_tick = msg.message == WM_TIMER && msg.wParam == WATCH;
                let retry_tick = msg.message == WM_TIMER && msg.wParam == RETRY;
                let pulse_tick = msg.message == WM_TIMER && msg.wParam == PULSE;
                if msg.message == COMMAND || watch_tick {
                    loop {
                        match commands.try_recv() {
                            Ok(byte) => {
                                if byte == 5 {
                                    watcher.pulse_enabled = false;
                                    watcher.finish_pulse();
                                    watcher.pending_pulse = None;
                                    continue;
                                }
                                if byte == 6 {
                                    watcher.pulse_enabled = true;
                                    continue;
                                }
                                if byte == 4 {
                                    watcher.stop_timers();
                                }
                                if !state.command(
                                    byte,
                                    || Scheme::protected_with(all_cursors),
                                    |s, m| watcher.refresh(s, m),
                                ) {
                                    break 'messages;
                                }
                            }
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => break 'messages,
                        }
                    }
                }
                if watcher.pending_pulse.is_some_and(|(_, end)| now >= end) {
                    watcher.pending_pulse = None;
                }
                if msg.message == PULSE_REPLAY {
                    hide_pulse_window(watcher.pulse_hwnd);
                    watcher.pulse_active = false;
                    let _ = replay_tx.send((msg.wParam as u32, msg.lParam as u32));
                } else if msg.message == PULSE_CANCEL {
                    hide_pulse_window(watcher.pulse_hwnd);
                    watcher.pulse_active = false;
                    if REPLAY_PENDING.load(Ordering::Relaxed) == 0 {
                        watcher.finish_pulse();
                    }
                } else if pulse_tick {
                    watcher.finish_pulse();
                } else if (cursor_changed || watch_tick || retry_tick)
                    && state.applied != 0
                    && let Some(scheme) = state.scheme.as_mut()
                {
                    let done =
                        watcher.sync_visible_cursor(scheme, usize::from(state.applied - 1), false);
                    if done || watcher.retry_until.is_some_and(|end| now >= end) {
                        watcher.set_retrying(false, now);
                    } else {
                        watcher.set_retrying(true, now);
                    }
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    watcher.stop_timers();
    state.finish(|s, m| watcher.refresh(s, m));
    true
}
