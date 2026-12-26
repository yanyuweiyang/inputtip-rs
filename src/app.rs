use crate::{
    badge::Badge,
    config::{self, Config},
    cursor::Pointer,
    diag,
    editor::{EditorReader, FieldCache},
    sense::{self, Focus, Mode, Punctuation, Sampler},
};
use std::{
    io,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
            Threading::CreateMutexW,
        },
        UI::{
            Accessibility::*,
            HiDpi::*,
            Input::{
                KeyboardAndMouse::{GetKeyState, VK_CAPITAL},
                *,
            },
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
    core::{s, w},
};

const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
const WM_POWERBROADCAST: u32 = 0x0218;
const NOTIFY_FOR_THIS_SESSION: u32 = 0;

struct SessionNotice {
    hwnd: HWND,
    module: HMODULE,
    unregister: Option<unsafe extern "system" fn(HWND) -> i32>,
}

impl SessionNotice {
    fn register(hwnd: HWND) -> Self {
        unsafe {
            let module = LoadLibraryW(w!("wtsapi32.dll"));
            if module.is_null() {
                return Self {
                    hwnd,
                    module: null_mut(),
                    unregister: None,
                };
            }
            let reg_proc = GetProcAddress(module, s!("WTSRegisterSessionNotification").cast());
            let unreg_proc = GetProcAddress(module, s!("WTSUnRegisterSessionNotification").cast());
            let mut unregister = None;
            if let Some(reg_fn) = reg_proc {
                let register: unsafe extern "system" fn(HWND, u32) -> i32 =
                    std::mem::transmute(reg_fn);
                if register(hwnd, NOTIFY_FOR_THIS_SESSION) != 0 {
                    unregister = unreg_proc.map(|f| {
                        std::mem::transmute::<_, unsafe extern "system" fn(HWND) -> i32>(f)
                    });
                }
            }
            Self {
                hwnd,
                module,
                unregister,
            }
        }
    }
}

impl Drop for SessionNotice {
    fn drop(&mut self) {
        unsafe {
            if let Some(unreg) = self.unregister.take() {
                unreg(self.hwnd);
            }
            if !self.module.is_null() {
                FreeLibrary(self.module);
            }
        }
    }
}

fn open_path(path: &Path) {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        ShellExecuteW(
            null_mut(),
            w!("open"),
            wide.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

const CHANGE: u32 = WM_APP + 1;
const READY: u32 = WM_APP + 2;
const TRAY: u32 = WM_APP + 3;
const SETTINGS: u32 = WM_APP + 4;
const SHELL_RESTART: u32 = WM_APP + 5;
const MENU_REQUEST: u32 = WM_APP + 6;
const FIELD_READY: u32 = WM_APP + 7;
const IDLE: usize = 1;
const MODE_WATCH: usize = 4;
const FIELD_SETTLE: usize = 5;
const FIELD_SETTLE_MS: u32 = 40;
const ACTIVE_INTERVAL_MS: u32 = 20;
const QUIET_INTERVAL_MS: u32 = 160;
const ACTIVE_WINDOW: Duration = Duration::from_millis(520);
const SWITCH_SETTLE: Duration = Duration::from_millis(65);
const UNKNOWN_GRACE: Duration = Duration::from_millis(400);

#[derive(Default)]
struct PointerFilter {
    settle_until: Option<Instant>,
    unknown_since: Option<Instant>,
}

impl PointerFilter {
    fn on_window_switch(&mut self, now: Instant) {
        self.settle_until = Some(now + SWITCH_SETTLE);
    }

    fn on_input_event(&mut self) {
        self.settle_until = None;
    }

    fn decide(
        &mut self,
        reading: sense::Reading,
        pointer_active: bool,
        now: Instant,
    ) -> Option<Mode> {
        if reading.unreadable && pointer_active {
            return None;
        }
        if reading.mode == Mode::Unknown {
            if !pointer_active {
                self.unknown_since = None;
                return Some(Mode::Unknown);
            }
            if reading.unreadable {
                self.unknown_since = None;
                return None;
            }
            let first = *self.unknown_since.get_or_insert(now);
            return (now.saturating_duration_since(first) >= UNKNOWN_GRACE)
                .then_some(Mode::Unknown);
        }
        self.unknown_since = None;
        if pointer_active && self.settle_until.is_some_and(|u| now < u) {
            return None;
        }
        self.settle_until = None;
        Some(reading.mode)
    }
}
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static QUEUED: AtomicBool = AtomicBool::new(false);
static IME_CHANGED: AtomicBool = AtomicBool::new(false);
static FOCUS_CHANGED: AtomicBool = AtomicBool::new(false);
static FIELD_CHANGED: AtomicBool = AtomicBool::new(false);
static WATCHED: AtomicUsize = AtomicUsize::new(0);
static CONTROL: AtomicUsize = AtomicUsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct ModeWatch {
    active_until: Option<Instant>,
    armed_ms: u32,
}

impl ModeWatch {
    fn interval(&mut self, now: Instant, enabled: bool, activity: bool) -> u32 {
        if !enabled {
            self.active_until = None;
            return 0;
        }
        if activity {
            self.active_until = Some(now + ACTIVE_WINDOW);
        }
        if self.active_until.is_some_and(|until| now < until) {
            ACTIVE_INTERVAL_MS
        } else {
            QUIET_INTERVAL_MS
        }
    }

    fn update(&mut self, hwnd: HWND, now: Instant, enabled: bool, activity: bool) {
        let interval = self.interval(now, enabled, activity);
        // Re-arming a running Win32 timer resets its countdown. While typing,
        // extend only the deadline so rapid input cannot postpone the next tick.
        if interval != self.armed_ms {
            unsafe {
                if interval == 0 {
                    KillTimer(hwnd, MODE_WATCH);
                    self.armed_ms = 0;
                } else if SetTimer(hwnd, MODE_WATCH, interval, None) != 0 {
                    self.armed_ms = interval;
                }
            }
        }
    }
}

unsafe extern "system" fn win_event(
    _: HWINEVENTHOOK,
    event: u32,
    source: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let front = WATCHED.load(Ordering::Relaxed) as HWND;
    let related =
        source == front || (!source.is_null() && unsafe { GetAncestor(source, GA_ROOT) } == front);
    if event != EVENT_SYSTEM_FOREGROUND && !related {
        return;
    }
    match event {
        EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_FOCUS => {
            FOCUS_CHANGED.store(true, Ordering::Relaxed);
        }
        EVENT_OBJECT_IME_CHANGE | EVENT_OBJECT_IME_SHOW | EVENT_OBJECT_IME_HIDE => {
            IME_CHANGED.store(true, Ordering::Relaxed);
        }
        // Browsers expose scroll viewports and editability changes as virtual
        // client objects, often without changing keyboard focus or the HWND.
        EVENT_OBJECT_STATECHANGE | EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_REORDER
            if object == OBJID_CLIENT || object == OBJID_WINDOW =>
        {
            FIELD_CHANGED.store(true, Ordering::Relaxed);
        }
        EVENT_OBJECT_LOCATIONCHANGE if object == OBJID_CARET || object == OBJID_CLIENT => {
            FIELD_CHANGED.store(true, Ordering::Relaxed);
        }
        EVENT_OBJECT_LOCATIONCHANGE if object != OBJID_CARET => {
            let control = CONTROL.load(Ordering::Relaxed) as HWND;
            if object != OBJID_WINDOW
                || (source != front
                    && source != control
                    && unsafe { IsChild(source, control) } == 0)
            {
                return;
            }
            FIELD_CHANGED.store(true, Ordering::Relaxed);
        }
        EVENT_OBJECT_CONTENTSCROLLED => {
            FIELD_CHANGED.store(true, Ordering::Relaxed);
        }
        _ => {}
    }
    let hwnd = WINDOW.load(Ordering::Relaxed) as HWND;
    if !hwnd.is_null() && !QUEUED.swap(true, Ordering::Relaxed) {
        unsafe {
            PostMessageW(hwnd, CHANGE, 0, 0);
        }
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION if wp != 0 => {
                PostQuitMessage(0);
                0
            }
            WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
                PostMessageW(hwnd, SETTINGS, wp, msg as isize);
                0
            }
            WM_WTSSESSION_CHANGE if matches!(wp, 1 | 3 | 8) => {
                PostMessageW(hwnd, SETTINGS, wp, msg as isize);
                0
            }
            WM_POWERBROADCAST if matches!(wp, 7 | 18) => {
                PostMessageW(hwnd, SETTINGS, wp, msg as isize);
                0
            }
            TRAY if matches!(lp as u32, WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU) => {
                PostMessageW(hwnd, MENU_REQUEST, 0, 0);
                0
            }
            _ if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                PostMessageW(hwnd, SHELL_RESTART, 0, 0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct Tray {
    data: NOTIFYICONDATAW,
    mode: Option<Mode>,
    punctuation: Punctuation,
    icon: HICON,
}
impl Tray {
    fn new(hwnd: HWND) -> Self {
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
            uCallbackMessage: TRAY,
            ..Default::default()
        };
        let mut tray = Self {
            data,
            mode: None,
            punctuation: Punctuation::None,
            icon: null_mut(),
        };
        tray.update(Mode::Unknown, Punctuation::None, true);
        tray
    }
    fn update(&mut self, mode: Mode, punct: Punctuation, add: bool) {
        if !add && self.mode == Some(mode) && self.punctuation == punct {
            return;
        }
        let state = match (mode, punct) {
            (Mode::Cn, Punctuation::Full) => "中文 · 全角标点",
            (Mode::Cn, Punctuation::Half) => "中文 · 半角标点",
            (Mode::En, Punctuation::Full) => "英文 · 全角",
            (Mode::En, Punctuation::Half) => "英文 · 半角标点",
            (Mode::Caps, _) => "大写",
            _ => "未识别",
        };
        let tip = format!("输入法提示 · {state}\n单击打开菜单");
        let mut buf = [0u16; 128];
        for (slot, ch) in buf.iter_mut().zip(tip.encode_utf16()) {
            *slot = ch;
        }
        self.data.szTip = buf;
        unsafe {
            let icon = crate::cursor::tray_icon(mode);
            self.data.hIcon = if icon.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                icon
            };
            let ok = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &self.data);
            if !self.icon.is_null() {
                DestroyIcon(self.icon);
            }
            self.icon = icon;
            // On an isolated desktop Explorer may be absent. TaskbarCreated retries registration.
            self.mode = Some(mode);
            self.punctuation = punct;
            if ok == 0 && !add {
                Shell_NotifyIconW(NIM_ADD, &self.data);
            }
        }
    }
    fn menu(
        &self,
        hwnd: HWND,
        pointer: bool,
        all_cursors: bool,
        badge: bool,
        autostart: bool,
        allowed: (bool, bool),
    ) -> i32 {
        unsafe {
            let popup = CreatePopupMenu();
            if popup.is_null() {
                return 0;
            }
            let check = |v| if v { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(
                popup,
                MF_STRING | check(pointer) | if allowed.0 { 0 } else { MF_GRAYED },
                1,
                w!("指针随输入状态变色"),
            );
            AppendMenuW(
                popup,
                MF_STRING | check(all_cursors),
                2,
                w!("接管全部系统指针（含缩放/移动）"),
            );
            AppendMenuW(
                popup,
                MF_STRING | check(badge) | if allowed.1 { 0 } else { MF_GRAYED },
                3,
                w!("在输入框左上角显示提示"),
            );
            AppendMenuW(popup, MF_STRING | check(autostart), 4, w!("开机自动启动"));
            AppendMenuW(popup, MF_SEPARATOR, 0, null());
            AppendMenuW(popup, MF_STRING, 5, w!("打开配置文件"));
            AppendMenuW(popup, MF_STRING, 6, w!("重新加载配置"));
            AppendMenuW(popup, MF_STRING, 7, w!("打开诊断日志"));
            AppendMenuW(popup, MF_SEPARATOR, 0, null());
            AppendMenuW(popup, MF_STRING, 8, w!("退出"));
            let mut p = POINT::default();
            GetCursorPos(&mut p);
            SetForegroundWindow(hwnd);
            diag::set_in_menu(true);
            let selected = TrackPopupMenu(
                popup,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                p.x,
                p.y,
                0,
                hwnd,
                null(),
            );
            diag::set_in_menu(false);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(popup);
            selected
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.data);
            if !self.icon.is_null() {
                DestroyIcon(self.icon);
            }
        }
    }
}

fn high_contrast() -> bool {
    unsafe {
        let mut hc = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            (&mut hc as *mut HIGHCONTRASTW).cast(),
            0,
        );
        hc.dwFlags & HCF_HIGHCONTRASTON != 0
    }
}

struct Owner {
    hwnd: HWND,
    mutex: HANDLE,
    hooks: Vec<HWINEVENTHOOK>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe {
            WINDOW.store(0, Ordering::Relaxed);
            for hk in self.hooks.drain(..) {
                UnhookWinEvent(hk);
            }
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
            CloseHandle(self.mutex);
        }
    }
}

fn config_error(hwnd: HWND, err: &io::Error) {
    let msg = format!("无法读写配置文件 {}：{err}", Config::path().display());
    diag::log("config", &msg);
    let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            hwnd,
            text.as_ptr(),
            w!("输入法提示"),
            MB_OK | MB_ICONWARNING,
        );
    }
}

fn save_switch(hwnd: HWND, key: &str, value: bool) -> bool {
    if let Err(err) = Config::set_switch(&Config::path(), key, value) {
        config_error(hwnd, &err);
        return false;
    }
    true
}

pub fn run(cli_pointer: bool, cli_badge: bool) -> io::Result<()> {
    run_on(
        Config::load_or_create()?,
        (cli_pointer, cli_badge),
        Pointer::new(std::env::current_exe()?),
        || unsafe { GetForegroundWindow() },
        w!("Local\\InputTipRust.Instance.v1"),
    )
}

fn run_on(
    mut cfg: Config,
    (cli_pointer, cli_badge): (bool, bool),
    mut pointer: Pointer,
    foreground: fn() -> HWND,
    instance_name: *const u16,
) -> io::Result<()> {
    let mut enable_pointer = cli_pointer && cfg.enable_pointer;
    let mut enable_badge = cli_badge && cfg.enable_badge;
    pointer.configure(cfg.all_cursors, cfg.remote_pulse);
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mutex = CreateMutexW(null(), 0, instance_name);
        if mutex.is_null() {
            return Err(io::Error::last_os_error());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(mutex);
            return Ok(());
        }
        let mut owner = Owner {
            mutex,
            hwnd: null_mut(),
            hooks: vec![],
        };
        let module = GetModuleHandleW(null());
        let class = w!("InputTipRust.Host");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_proc),
            hInstance: module,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("输入法提示 · Rust"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        owner.hwnd = hwnd;
        let _session_notice = SessionNotice::register(hwnd);
        diag::spawn_watchdog();
        diag::log(
            "app",
            &format!(
                "started pointer={enable_pointer} badge={enable_badge} all_cursors={} remote_pulse={}",
                cfg.all_cursors, cfg.remote_pulse
            ),
        );
        WINDOW.store(hwnd as usize, Ordering::Relaxed);
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        for event in [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_OBJECT_FOCUS,
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_TEXTSELECTIONCHANGED,
            EVENT_OBJECT_IME_CHANGE,
            EVENT_OBJECT_IME_SHOW,
            EVENT_OBJECT_IME_HIDE,
            EVENT_OBJECT_CONTENTSCROLLED,
        ] {
            let hk = SetWinEventHook(
                event,
                event,
                null_mut(),
                Some(win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            if !hk.is_null() {
                owner.hooks.push(hk);
            }
        }
        // WM_INPUT is only a wake-up signal. The program never requests the keyboard payload.
        let device = RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: 6,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
        if SetTimer(hwnd, IDLE, 1200, None) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut badge = Badge::new()?;
        let mut tray = Tray::new(hwnd);
        let states = Sampler::new("input-state", hwnd, READY, || {
            let mut reader = sense::ModeReader::default();
            move |(focus, caps, auto_target): (Focus, bool, Option<Mode>)| {
                if let Some(target) = auto_target {
                    if !sense::apply_ime_mode(focus, target) {
                        diag::log(
                            "rule",
                            "target changed or IME did not confirm requested mode",
                        );
                    }
                }
                (focus, reader.read_focus(focus, caps))
            }
        })?;
        let fields = Sampler::new("focused-editor", hwnd, FIELD_READY, || {
            let reader = EditorReader::new();
            move |focus| (focus, reader.locate(focus))
        })?;
        let mut respect_contrast = high_contrast();
        let mut last_source = None;
        let mut state = Mode::Unknown;
        let mut punct = Punctuation::None;
        let mut epoch = 0;
        let mut focus = Focus::capture(foreground(), epoch);
        let mut active_proc = config::process_name_of(focus.foreground as HWND);
        let mut last_fg_pid = 0u32;
        if focus.foreground != 0 {
            GetWindowThreadProcessId(focus.foreground as HWND, &mut last_fg_pid);
        }
        pointer.set_pulse_allowed(
            active_proc
                .as_deref()
                .is_none_or(|p| !cfg.disables_pulse(p)),
        );
        let mut pending_auto: Option<Mode> = None;
        let sample_mode = |target, auto_target| {
            states.request_merging(
                (target, GetKeyState(VK_CAPITAL as i32) & 1 != 0, auto_target),
                |(previous, _, rule), (next, _, next_rule)| {
                    if previous.same_windows(*next) && next_rule.is_none() {
                        *next_rule = rule;
                    }
                },
            )
        };
        let mut anchor = FieldCache::default();
        let mut field_dirty = false;
        let mut watch = ModeWatch::default();
        let mut pointer_filter = PointerFilter::default();
        let mut last_mode_request = Instant::now();
        let mut last_field_request = Instant::now();
        let mut settle_until: Option<Instant> = None;
        WATCHED.store(focus.foreground, Ordering::Relaxed);
        CONTROL.store(focus.control, Ordering::Relaxed);
        sample_mode(focus, pending_auto.take());
        if enable_badge {
            fields.request(focus);
        }
        let mut msg = MSG::default();
        loop {
            let status = GetMessageW(&mut msg, null_mut(), 0, 0);
            if status == -1 {
                return Err(io::Error::last_os_error());
            }
            if status == 0 {
                break;
            }
            diag::beat();
            if msg.hwnd == hwnd {
                let now = Instant::now();
                if msg.message == CHANGE {
                    QUEUED.store(false, Ordering::Relaxed);
                    if FIELD_CHANGED.swap(false, Ordering::Relaxed) {
                        field_dirty = true;
                        // Chromium sometimes reports only a caret location event, before
                        // it publishes the edited element's new bounds. Only query the
                        // editor; never position the badge from the caret or the mouse.
                        if enable_badge
                            && (settle_until.is_some()
                                || SetTimer(hwnd, FIELD_SETTLE, FIELD_SETTLE_MS, None) != 0)
                        {
                            settle_until = Some(now + Duration::from_millis(480));
                        }
                    }
                    if FOCUS_CHANGED.swap(false, Ordering::Relaxed) {
                        epoch = epoch.wrapping_add(1);
                        field_dirty = true;
                    }
                }
                let target = Focus::capture(foreground(), epoch);
                let switched = target != focus;
                if switched {
                    if !target.same_windows(focus) {
                        state = Mode::Unknown;
                        punct = Punctuation::None;
                        anchor = FieldCache::default();
                        badge.hide();
                        pointer_filter.on_window_switch(now);
                        active_proc = config::process_name_of(target.foreground as HWND);
                        pointer.set_pulse_allowed(
                            active_proc
                                .as_deref()
                                .is_none_or(|p| !cfg.disables_pulse(p)),
                        );
                        let mut cur_pid = 0u32;
                        if target.foreground != 0 {
                            GetWindowThreadProcessId(target.foreground as HWND, &mut cur_pid);
                        }
                        if cur_pid != 0 && cur_pid != last_fg_pid {
                            if let Some(proc_name) = active_proc.as_deref()
                                && let Some(auto_mode) = cfg.auto_mode_for(proc_name)
                            {
                                pending_auto = Some(auto_mode);
                                diag::log("rule", &format!("auto {proc_name} -> {auto_mode:?}"));
                            }
                            last_fg_pid = cur_pid;
                        }
                    } else {
                        anchor.rechecking(now);
                    }
                    focus = target;
                    WATCHED.store(focus.foreground, Ordering::Relaxed);
                    CONTROL.store(focus.control, Ordering::Relaxed);
                    field_dirty = true;
                }

                let keyboard = msg.message == WM_INPUT;
                let change = msg.message == CHANGE;
                let ime_event = change && IME_CHANGED.swap(false, Ordering::Relaxed);
                if keyboard || ime_event {
                    pointer_filter.on_input_event();
                }
                let activity = keyboard || switched || ime_event;
                let mut query = activity;
                match msg.message {
                    CHANGE => {
                        // Caret and geometry events can be very frequent. They may
                        // prompt a read, but do not by themselves keep the fast timer alive.
                        query |= now.duration_since(last_mode_request)
                            >= Duration::from_millis(u64::from(ACTIVE_INTERVAL_MS));
                    }
                    WM_TIMER if msg.wParam != FIELD_SETTLE => query = true,
                    READY => {
                        // IME signals belong to the native keyboard target, independently of virtual-field focus churn.
                        if let Some((source, reading)) = states.take()
                            && focus.same_windows(source)
                        {
                            let source = reading.source();
                            if last_source != Some(source) {
                                diag::log("ime", source);
                                last_source = Some(source);
                            }
                            state = reading.confirmed_mode();
                            punct = match cfg.punctuation {
                                config::PunctuationDisplay::Auto => reading.confirmed_punctuation(),
                                config::PunctuationDisplay::On => reading.raw_punctuation(),
                                config::PunctuationDisplay::Off => Punctuation::None,
                            };
                            tray.update(state, punct, false);
                            if enable_pointer
                                && !respect_contrast
                                && let Some(target_mode) =
                                    pointer_filter.decide(reading, pointer.is_active(), now)
                            {
                                pointer.set(target_mode);
                            }
                        }
                    }
                    FIELD_READY => {
                        if let Some((source, result)) = fields.take()
                            && source == focus
                        {
                            anchor.update(focus, result, now);
                        }
                    }
                    SETTINGS => {
                        match msg.lParam as u32 {
                            WM_SETTINGCHANGE => {
                                if msg.wParam == SPI_SETCURSORS as usize {
                                    pointer.scheme_changed();
                                } else if msg.wParam == 0x2029 {
                                    diag::log(
                                        "settings",
                                        "pointer base size changed; resetting cursor worker",
                                    );
                                    pointer.stop();
                                }
                            }
                            WM_DISPLAYCHANGE => {
                                diag::log(
                                    "display",
                                    "display geometry/DPI changed; resetting cursor worker",
                                );
                                pointer.stop();
                            }
                            WM_WTSSESSION_CHANGE | WM_POWERBROADCAST => {
                                diag::log(
                                    "session",
                                    "session unlock/connect or power resume; resetting cursor worker",
                                );
                                pointer.stop();
                            }
                            _ => {}
                        }
                        respect_contrast = high_contrast();
                        if respect_contrast {
                            pointer.stop();
                        }
                        field_dirty = true;
                        query = true;
                    }
                    SHELL_RESTART => {
                        tray.update(tray.mode.unwrap_or_default(), tray.punctuation, true)
                    }
                    MENU_REQUEST => {
                        let autostart = config::is_autostart_enabled();
                        match tray.menu(
                            hwnd,
                            enable_pointer,
                            cfg.all_cursors,
                            enable_badge,
                            autostart,
                            (cli_pointer, cli_badge),
                        ) {
                            1 => {
                                if !save_switch(hwnd, "pointer", !enable_pointer) {
                                    continue;
                                }
                                enable_pointer = !enable_pointer;
                                cfg.enable_pointer = enable_pointer;
                                if !enable_pointer {
                                    pointer.stop();
                                }
                            }
                            2 => {
                                if !save_switch(hwnd, "all_cursors", !cfg.all_cursors) {
                                    continue;
                                }
                                cfg.all_cursors = !cfg.all_cursors;
                                pointer.configure(cfg.all_cursors, cfg.remote_pulse);
                                diag::log("config", &format!("all_cursors={}", cfg.all_cursors));
                            }
                            3 => {
                                if !save_switch(hwnd, "badge", !enable_badge) {
                                    continue;
                                }
                                enable_badge = !enable_badge;
                                cfg.enable_badge = enable_badge;
                                anchor = FieldCache::default();
                                field_dirty = true;
                            }
                            4 => {
                                let next = !autostart;
                                if let Err(err) = config::set_autostart(next) {
                                    diag::log("autostart", &format!("failed ({next}): {err}"));
                                } else {
                                    diag::log("autostart", &format!("set={next}"));
                                }
                            }
                            5 => {
                                let path = Config::path();
                                if !path.exists() {
                                    if let Err(err) = Config::load_or_create() {
                                        config_error(hwnd, &err);
                                        continue;
                                    }
                                }
                                open_path(&path);
                            }
                            6 => {
                                cfg = match Config::load_or_create() {
                                    Ok(loaded) => loaded,
                                    Err(err) => {
                                        config_error(hwnd, &err);
                                        continue;
                                    }
                                };
                                enable_pointer = cli_pointer && cfg.enable_pointer;
                                enable_badge = cli_badge && cfg.enable_badge;
                                if !enable_pointer {
                                    pointer.stop();
                                }
                                pointer.configure(cfg.all_cursors, cfg.remote_pulse);
                                pointer.set_pulse_allowed(
                                    active_proc
                                        .as_deref()
                                        .is_none_or(|p| !cfg.disables_pulse(p)),
                                );
                                anchor = FieldCache::default();
                                field_dirty = true;
                                diag::log("config", "reloaded");
                            }
                            7 => open_path(&diag::ensure_log_file()),
                            8 => break,
                            _ => {}
                        }
                        query = true;
                    }
                    _ => {}
                }
                watch.update(
                    hwnd,
                    now,
                    focus.foreground != 0 && (enable_pointer || enable_badge),
                    activity,
                );
                if query {
                    sample_mode(focus, pending_auto.take());
                    last_mode_request = now;
                }
                // Poll geometry on the ordinary mode timer as well: Chromium can
                // change readonly or clip a focused field without a WinEvent.
                // Coalesce bursts independently of the 20ms IME timer.
                if settle_until.is_some_and(|end| now >= end || !enable_badge) {
                    KillTimer(hwnd, FIELD_SETTLE);
                    settle_until = None;
                }
                let elapsed = now.duration_since(last_field_request);
                let layout_tick = keyboard || change || msg.message == WM_TIMER;
                let interval = if settle_until.is_some() {
                    FIELD_SETTLE_MS - 4
                } else {
                    100
                };
                if enable_badge
                    && (switched
                        || (field_dirty && elapsed >= Duration::from_millis(25))
                        || (layout_tick && elapsed >= Duration::from_millis(u64::from(interval))))
                {
                    fields.request(focus);
                    last_field_request = now;
                    field_dirty = false;
                }
                let badge_hidden_by_rule =
                    active_proc.as_deref().is_some_and(|p| cfg.hides_badge(p));
                if enable_badge
                    && state != Mode::Unknown
                    && !badge_hidden_by_rule
                    && let Some(rect) = anchor.get(focus, now)
                {
                    badge.show(state, punct, rect, focus.input());
                } else {
                    badge.hide();
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pointer_filter_absorbs_switch_blips_and_transient_unknown_without_delaying_input() {
        let mut filter = PointerFilter::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let reading = |mode, unreadable| sense::Reading {
            mode,
            unreadable,
            punctuation: Punctuation::None,
            punctuation_reliable: false,
        };

        // Inactive pointer passes Unknown immediately.
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), false, at(0)),
            Some(Mode::Unknown)
        );

        // Window switch holds transient En during the 65 ms settle window, then applies settled mode.
        filter.on_window_switch(at(10));
        assert_eq!(filter.decide(reading(Mode::En, false), true, at(20)), None);
        assert_eq!(filter.decide(reading(Mode::En, false), true, at(74)), None);
        assert_eq!(
            filter.decide(reading(Mode::Cn, false), true, at(75)),
            Some(Mode::Cn)
        );

        // Keyboard or IME event cancels the settle window immediately.
        filter.on_window_switch(at(100));
        assert_eq!(filter.decide(reading(Mode::En, false), true, at(110)), None);
        filter.on_input_event();
        assert_eq!(
            filter.decide(reading(Mode::En, false), true, at(110)),
            Some(Mode::En)
        );

        // Unreadable Unknown never resets an active pointer.
        assert_eq!(
            filter.decide(reading(Mode::Unknown, true), true, at(200)),
            None
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, true), true, at(900)),
            None
        );

        // Readable untracked Unknown resets only after 400 ms continuous unknown.
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(1000)),
            None
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(1399)),
            None
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(1400)),
            Some(Mode::Unknown)
        );

        // A valid reading resets the unknown grace timer.
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(1500)),
            Some(Mode::Unknown)
        );
        assert_eq!(
            filter.decide(reading(Mode::Cn, false), true, at(1600)),
            Some(Mode::Cn)
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(1700)),
            None
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(2099)),
            None
        );
        assert_eq!(
            filter.decide(reading(Mode::Unknown, false), true, at(2100)),
            Some(Mode::Unknown)
        );
    }

    #[test]
    fn mode_watch_covers_delayed_commits_without_staying_fast_when_idle() {
        let mut watch = ModeWatch::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(watch.interval(at(0), true, false), QUIET_INTERVAL_MS);
        assert_eq!(watch.interval(at(8), true, true), ACTIVE_INTERVAL_MS);
        for ms in [28, 48, 68, 108, 168, 508] {
            assert_eq!(watch.interval(at(ms), true, false), ACTIVE_INTERVAL_MS);
        }
        assert_eq!(watch.interval(at(510), true, true), ACTIVE_INTERVAL_MS);
        assert_eq!(watch.interval(at(1029), true, false), ACTIVE_INTERVAL_MS);
        assert_eq!(watch.interval(at(1030), true, false), QUIET_INTERVAL_MS);
        assert_eq!(watch.interval(at(1050), true, true), ACTIVE_INTERVAL_MS);
        assert_eq!(watch.interval(at(1060), false, false), 0);
        assert_eq!(watch.interval(at(1070), true, false), QUIET_INTERVAL_MS);
    }

    #[test]
    #[ignore = "test host for tools/bench_switch.py on a private Windows desktop"]
    fn controlled_editor() {
        static FIXTURE: AtomicUsize = AtomicUsize::new(0);
        let hwnd = std::env::var("INPUTTIP_BENCH_WINDOW")
            .unwrap()
            .parse()
            .unwrap();
        FIXTURE.store(hwnd, Ordering::Relaxed);
        let worker = std::env::var_os("INPUTTIP_BENCH_POINTER_EXE").map(std::path::PathBuf::from);
        run_on(
            Config {
                enable_pointer: worker.is_some(),
                enable_badge: true,
                ..Config::default()
            },
            (true, true),
            Pointer::new(worker.unwrap_or_else(|| std::env::current_exe().unwrap())),
            || FIXTURE.load(Ordering::Relaxed) as HWND,
            w!("Local\\InputTipRust.Bench.v1"),
        )
        .unwrap();
    }
}
