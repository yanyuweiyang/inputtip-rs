//! Lightweight rotating diagnostic log and UI-thread heartbeat watchdog.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_LOG_BYTES: u64 = 256 * 1024;
static START: OnceLock<Instant> = OnceLock::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());
static HEARTBEAT: AtomicU64 = AtomicU64::new(0);
static IN_MENU: AtomicBool = AtomicBool::new(false);
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);

pub fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("InputTipRust");
    let _ = fs::create_dir_all(&dir);
    dir.join("diagnostic.log")
}

pub fn ensure_log_file() -> PathBuf {
    let path = log_path();
    if !path.exists() {
        log("diag", "diagnostic log initialized");
    }
    path
}

pub fn log(tag: &str, msg: &str) {
    let start = *START.get_or_init(Instant::now);
    let uptime_ms = start.elapsed().as_millis();
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = log_path();
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let old = path.with_file_name("diagnostic.log.old");
        let _ = fs::rename(&path, &old);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{uptime_ms:09}ms] [{tag}] {msg}");
    }
}

pub fn beat() {
    HEARTBEAT.fetch_add(1, Ordering::Relaxed);
}

pub fn set_in_menu(in_menu: bool) {
    IN_MENU.store(in_menu, Ordering::Relaxed);
}

pub fn spawn_watchdog() {
    if WATCHDOG_STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = START.get_or_init(Instant::now);
    let _ = std::thread::Builder::new()
        .name("ui-watchdog".into())
        .spawn(|| {
            let mut last = HEARTBEAT.load(Ordering::Relaxed);
            let mut warned = false;
            loop {
                std::thread::sleep(Duration::from_secs(3));
                let now = HEARTBEAT.load(Ordering::Relaxed);
                if now != last {
                    last = now;
                    if warned {
                        warned = false;
                        log("watchdog", "UI message loop recovered");
                    }
                    continue;
                }
                if !warned && !IN_MENU.load(Ordering::Relaxed) {
                    warned = true;
                    log("watchdog", "UI message loop stalled > 3s");
                }
            }
        });
}
