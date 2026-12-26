//! Persistent INI configuration, per-application rules, and reliable autostart.
use crate::sense::Mode;
use std::{
    fs, io,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HWND},
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
                RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
                RegGetValueW, RegOpenKeyExW, RegSetValueExW,
            },
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    },
    core::w,
};

const RUN_KEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APPROVED_KEY: *const u16 =
    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE_NAME: *const u16 = w!("InputTipRust");

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum PunctuationDisplay {
    #[default]
    Auto,
    On,
    Off,
}

impl PunctuationDisplay {
    fn parse(raw: &str, fallback: Self) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "1" | "true" | "yes" | "on" => Self::On,
            "0" | "false" | "no" | "off" => Self::Off,
            _ => fallback,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub enable_pointer: bool,
    pub enable_badge: bool,
    pub punctuation: PunctuationDisplay,
    pub all_cursors: bool,
    pub remote_pulse: bool,
    pub auto_en: Vec<String>,
    pub auto_cn: Vec<String>,
    pub hide_badge: Vec<String>,
    pub no_pulse: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enable_pointer: true,
            enable_badge: true,
            punctuation: PunctuationDisplay::Auto,
            all_cursors: true,
            remote_pulse: true,
            auto_en: Vec::new(),
            auto_cn: Vec::new(),
            hide_badge: Vec::new(),
            no_pulse: Vec::new(),
        }
    }
}

fn parse_bool(raw: &str, fallback: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn parse_list(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn contains_proc(list: &[String], proc_name: &str) -> bool {
    let lower = proc_name.to_ascii_lowercase();
    list.iter().any(|entry| entry == &lower)
}

impl Config {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("InputTipRust").join("config.ini")
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut section = String::new();
        for raw in text.lines() {
            let line = raw.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[')
                && let Some(name) = rest.strip_suffix(']')
            {
                section = name.trim().to_ascii_lowercase();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match (section.as_str(), key.as_str()) {
                ("general", "pointer") => cfg.enable_pointer = parse_bool(value, cfg.enable_pointer),
                ("general", "badge") => cfg.enable_badge = parse_bool(value, cfg.enable_badge),
                ("general", "punctuation") => {
                    cfg.punctuation = PunctuationDisplay::parse(value, cfg.punctuation)
                }
                ("general", "all_cursors") => {
                    cfg.all_cursors = parse_bool(value, cfg.all_cursors)
                }
                ("general", "remote_pulse") => {
                    cfg.remote_pulse = parse_bool(value, cfg.remote_pulse)
                }
                ("rules", "auto_en") => cfg.auto_en = parse_list(value),
                ("rules", "auto_cn") => cfg.auto_cn = parse_list(value),
                ("rules", "hide_badge") => cfg.hide_badge = parse_list(value),
                ("rules", "no_pulse") => cfg.no_pulse = parse_list(value),
                _ => {}
            }
        }
        cfg
    }

    pub fn format(&self) -> String {
        let fmt_bool = |v: bool| if v { "true" } else { "false" };
        let auto_en_line = if self.auto_en.is_empty() {
            "# auto_en = powershell.exe, pwsh.exe, cmd.exe, windowsterminal.exe".to_string()
        } else {
            format!("auto_en = {}", self.auto_en.join(", "))
        };
        let auto_cn_line = if self.auto_cn.is_empty() {
            "# auto_cn = weixin.exe, wechat.exe".to_string()
        } else {
            format!("auto_cn = {}", self.auto_cn.join(", "))
        };
        let hide_badge_line = if self.hide_badge.is_empty() {
            "# hide_badge = game.exe".to_string()
        } else {
            format!("hide_badge = {}", self.hide_badge.join(", "))
        };
        let no_pulse_line = if self.no_pulse.is_empty() {
            "# no_pulse =".to_string()
        } else {
            format!("no_pulse = {}", self.no_pulse.join(", "))
        };
        format!(
            "# InputTip Rust 配置文件（修改后在托盘点击“重新加载配置”即可生效）\n\
             [general]\n\
             # 是否启用鼠标指针随输入法变色\n\
             pointer = {}\n\
             # 是否在输入框左上角显示提示牌\n\
             badge = {}\n\
             # 是否在提示牌上显示全/半角标点（auto=按输入法自动适配，on=始终显示，off=隐藏）\n\
             punctuation = {}\n\
             # 是否接管全部 11 种系统光标（关闭时仅接管箭头/文本/手形/后台工作）\n\
             all_cursors = {}\n\
             # 是否启用远程桌面静止变色脉冲（OCR_UP 共享槽）\n\
             remote_pulse = {}\n\
             \n\
             [rules]\n\
             # 切入以下进程时自动切换为英文（填写 exe 文件名，逗号或分号分隔）\n\
             {auto_en_line}\n\
             # 切入以下进程时自动切换为中文\n\
             {auto_cn_line}\n\
             # 以下进程内隐藏输入框左上角提示牌\n\
             {hide_badge_line}\n\
             # 以下进程内禁用远程静止变色脉冲\n\
             {no_pulse_line}\n",
            fmt_bool(self.enable_pointer),
            fmt_bool(self.enable_badge),
            self.punctuation.as_str(),
            fmt_bool(self.all_cursors),
            fmt_bool(self.remote_pulse),
        )
    }

    fn read_or_create(path: &Path) -> io::Result<String> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                use std::io::Write;
                fs::create_dir_all(path.parent().unwrap())?;
                let text = Self::default().format();
                match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                    Ok(mut file) => { file.write_all(text.as_bytes())?; Ok(text) }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => fs::read_to_string(path),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    pub fn load_or_create() -> io::Result<Self> {
        Ok(Self::parse(&Self::read_or_create(&Self::path())?))
    }

    pub fn set_switch(path: &Path, key: &str, value: bool) -> io::Result<()> {
        use std::io::Write;
        let original = Self::read_or_create(path)?;
        let mut text = String::new();
        let mut general = false;
        let mut updated = false;
        let newline = if original.contains("\r\n") { "\r\n" } else { "\n" };
        for line in original.split_inclusive('\n') {
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if let Some(section) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                general = section.trim().eq_ignore_ascii_case("general");
            }
            if general && trimmed.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key)) {
                text.push_str(&format!("{key} = {value}{newline}"));
                updated = true;
            } else {
                text.push_str(line);
            }
        }
        if !updated {
            text.push_str(&format!("{newline}[general]{newline}{key} = {value}{newline}"));
        }
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&temp)?;
        let result = (|| {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)
        })();
        if result.is_err() { let _ = fs::remove_file(temp); }
        result
    }

    pub fn auto_mode_for(&self, proc_name: &str) -> Option<Mode> {
        if contains_proc(&self.auto_en, proc_name) {
            Some(Mode::En)
        } else if contains_proc(&self.auto_cn, proc_name) {
            Some(Mode::Cn)
        } else {
            None
        }
    }

    pub fn hides_badge(&self, proc_name: &str) -> bool {
        contains_proc(&self.hide_badge, proc_name)
    }

    pub fn disables_pulse(&self, proc_name: &str) -> bool {
        contains_proc(&self.no_pulse, proc_name)
    }
}

pub fn process_name_of(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
    }
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut len = 0u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut len,
        ) != 0
            || len <= 2
        {
            return false;
        }
        let mut bytes = [0u8; 16];
        let mut size = size_of::<[u8; 16]>() as u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_KEY,
            VALUE_NAME,
            RRF_RT_REG_BINARY,
            null_mut(),
            bytes.as_mut_ptr().cast(),
            &mut size,
        ) == 0
            && size >= 1
        {
            // Task Manager stores 0x02/0x06 when enabled and odd values (e.g. 0x03) when disabled.
            if bytes[0] != 0x02 && bytes[0] != 0x06 {
                return false;
            }
        }
        true
    }
}

pub fn set_autostart(enabled: bool) -> io::Result<()> {
    unsafe {
        let mut key: HKEY = null_mut();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            0,
            null_mut(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null_mut(),
            &mut key,
            null_mut(),
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let result = if enabled {
            let exe = std::env::current_exe()?;
            let mut quoted = vec![b'"' as u16];
            quoted.extend(exe.as_os_str().encode_wide());
            quoted.extend([b'"' as u16, 0]);
            let status = RegSetValueExW(
                key,
                VALUE_NAME,
                0,
                REG_SZ,
                quoted.as_ptr().cast(),
                (quoted.len() * 2) as u32,
            );
            if status != 0 {
                Err(io::Error::from_raw_os_error(status as i32))
            } else {
                // Clear any stale Task Manager disabled stamp if present.
                let mut approved: HKEY = null_mut();
                if RegOpenKeyExW(HKEY_CURRENT_USER, APPROVED_KEY, 0, KEY_SET_VALUE, &mut approved)
                    == 0
                {
                    RegDeleteValueW(approved, VALUE_NAME);
                    RegCloseKey(approved);
                }
                Ok(())
            }
        } else {
            let status = RegDeleteValueW(key, VALUE_NAME);
            if status == 0 || status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        };
        RegCloseKey(key);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_edit_preserves_rules_comments_and_unreadable_files() {
        let dir = std::env::temp_dir().join(format!("inputtip-config-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.ini");
        fs::write(&path, "[general]\npointer = true\n[rules]\n# custom\nauto_cn = demo.exe\n").unwrap();
        Config::set_switch(&path, "badge", false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# custom"));
        let cfg = Config::parse(&text);
        assert!(cfg.enable_pointer && !cfg.enable_badge);
        assert_eq!(cfg.auto_cn, ["demo.exe"]);
        fs::write(&path, [0xff, 0xfe, 0x41, 0]).unwrap();
        assert!(Config::read_or_create(&path).is_err());
        assert!(Config::set_switch(&path, "pointer", false).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, 0x41, 0]);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn config_round_trips_and_matches_rules_case_insensitively() {
        let input = Config {
            enable_pointer: true,
            enable_badge: false,
            punctuation: PunctuationDisplay::Off,
            all_cursors: false,
            remote_pulse: true,
            auto_en: vec!["powershell.exe".into(), "code.exe".into()],
            auto_cn: vec!["weixin.exe".into()],
            hide_badge: vec!["game.exe".into()],
            no_pulse: vec!["obs64.exe".into()],
        };
        let parsed = Config::parse(&input.format());
        assert_eq!(parsed, input);
        assert_eq!(parsed.auto_mode_for("PowerShell.EXE"), Some(Mode::En));
        assert_eq!(parsed.auto_mode_for("WEIXIN.exe"), Some(Mode::Cn));
        assert_eq!(parsed.auto_mode_for("notepad.exe"), None);
        assert!(parsed.hides_badge("GAME.EXE"));
        assert!(!parsed.hides_badge("notepad.exe"));
        assert!(parsed.disables_pulse("OBS64.EXE"));
    }

    #[test]
    fn config_ignores_comments_and_handles_semicolons() {
        let text = "\u{feff}# header\n[general]\npointer = 0\n; ignored\nall_cursors = yes\n[rules]\nauto_en = cmd.exe; pwsh.exe , \n";
        let cfg = Config::parse(text);
        assert!(!cfg.enable_pointer);
        assert!(cfg.enable_badge);
        assert_eq!(cfg.punctuation, PunctuationDisplay::Auto);
        assert!(cfg.all_cursors);
        assert!(cfg.remote_pulse);
        assert_eq!(cfg.auto_en, vec!["cmd.exe", "pwsh.exe"]);
    }
}
