#![windows_subsystem = "windows"]

mod app;
mod badge;
mod config;
mod cursor;
mod diag;
mod editor;
mod hover;
mod sense;

fn finish_gui_startup() {
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        System::Threading::{GetStartupInfoW, STARTF_FORCEOFFFEEDBACK, STARTUPINFOW},
        UI::WindowsAndMessaging::*,
    };
    unsafe {
        let mut startup = STARTUPINFOW::default();
        GetStartupInfoW(&mut startup);
        if startup.dwFlags & STARTF_FORCEOFFFEEDBACK != 0 {
            return;
        }
        // A message posted before GetMessage can be consumed without the thread
        // ever becoming input-idle. Wait for one timer message before tray setup.
        let timer = SetTimer(null_mut(), 0, USER_TIMER_MINIMUM, None);
        if timer != 0 {
            let mut msg = MSG::default();
            loop {
                let status = GetMessageW(&mut msg, null_mut(), 0, 0);
                if status == 0 {
                    PostQuitMessage(msg.wParam as i32);
                    break;
                }
                if status < 0 || (msg.message == WM_TIMER && msg.wParam == timer) {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            KillTimer(null_mut(), timer);
        }
    }
}

fn main() {
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    finish_gui_startup();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let _ = args.iter().any(|a| a == "--native-pointer");
    if args.iter().any(|a| a == "--cursor-scheme-guard") {
        cursor::scheme_guard();
        return;
    }
    if args.iter().any(|a| a == "--cursor-worker") {
        let all_cursors = !args.iter().any(|a| a == "--core-cursors");
        let remote_pulse = !args.iter().any(|a| a == "--no-pulse");
        cursor::worker(all_cursors, remote_pulse);
        return;
    }
    if let Err(error) = app::run(
        !args.iter().any(|a| a == "--no-pointer"),
        !args.iter().any(|a| a == "--no-badge"),
    ) {
        let text: Vec<u16> = format!("输入法提示启动失败\n{error}\0")
            .encode_utf16()
            .collect();
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                windows_sys::core::w!("输入法提示"),
                0x10,
            );
        }
    }
}
