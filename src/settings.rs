//! User settings, stored as `key=value` lines in %LOCALAPPDATA%\Mellowcap\settings.ini.

use std::path::PathBuf;
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::*;
use windows::core::*;

/// Picks the German or English text for the Windows display language.
pub fn tr(en: &'static str, de: &'static str) -> &'static str {
    static GERMAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *GERMAN.get_or_init(|| unsafe { GetUserDefaultUILanguage() & 0x3ff == 0x07 }) { de } else { en }
}

macro_rules! settings {
    ($($(#[$doc:meta])* $name:ident: $ty:ty = $default:expr,)*) => {
        #[derive(Clone, PartialEq, Debug)]
        pub struct Settings { $($(#[$doc])* pub $name: $ty,)* }

        impl Default for Settings {
            fn default() -> Self { Self { $($name: $default,)* } }
        }

        impl Settings {
            fn parse(text: &str) -> Self {
                let mut s = Self::default();
                for line in text.lines() {
                    let Some((key, value)) = line.split_once('=') else { continue };
                    match key {
                        $(stringify!($name) => s.$name = value.parse().unwrap_or(s.$name),)*
                        _ => {}
                    }
                }
                s
            }

            fn format(&self) -> String {
                let mut out = String::new();
                $(out += &format!("{}={}\n", stringify!($name), self.$name);)*
                out
            }
        }
    };
}

settings! {
    /// Copy edits to the clipboard again as they are made.
    auto_copy: bool = true,
    auto_save_shots: bool = true,
    /// Keep HDR content in a second file next to the screenshot.
    hdr_shots: bool = true,
    auto_save_recordings: bool = true,
    /// Record HDR monitors in HDR instead of converting them to SDR.
    hdr_recordings: bool = false,
    ask_to_save: bool = false,
    multiple_windows: bool = false,
    border: bool = false,
    border_color: u32 = 0x000000,
    border_width: u32 = 2,
    /// Handle Win+Shift+S, Win+Shift+R and Win+Shift+T instead of the built-in tool.
    take_over_shortcuts: bool = true,
    print_key: bool = true,
    /// 0 = follow Windows, 1 = light, 2 = dark.
    theme: u32 = 0,
    record_mic: bool = false,
    record_audio: bool = true,
    /// Empty = the Windows Screenshots folder.
    shots_folder: String = String::new(),
    /// Empty = "Screen Recordings" in Videos.
    recordings_folder: String = String::new(),
    /// 0 = rectangle, 1 = window, 3 = freeform.
    shape: u32 = 0,
    /// 0 = HEX, 1 = RGB, 2 = HSL.
    color_format: u32 = 0,
    remove_line_breaks: bool = false,
    pen_color: u32 = 0xe81224,
    pen_width: u32 = 4,
    highlighter_color: u32 = 0xffe600,
    highlighter_width: u32 = 20,
    shape_color: u32 = 0xe81224,
    shape_width: u32 = 4,
    text_color: u32 = 0xe81224,
    text_size: u32 = 28,
}

pub fn local_app_data() -> PathBuf {
    known_folder(&FOLDERID_LocalAppData).unwrap_or_else(std::env::temp_dir)
}

/// Holds the settings and the log. `MELLOWCAP_DATA` moves it, for tests and portable use.
pub fn data_dir() -> PathBuf {
    let dir = std::env::var_os("MELLOWCAP_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| local_app_data().join("Mellowcap"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None).ok()?;
        let path = p.to_hstring().to_os_string();
        CoTaskMemFree(Some(p.0.cast()));
        Some(path.into())
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read_to_string(data_dir().join("settings.ini")).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    pub fn save(&self) {
        if let Err(e) = std::fs::write(data_dir().join("settings.ini"), self.format()) {
            crate::log!("settings not saved: {e}");
        }
    }

    pub fn dark(&self) -> bool {
        match self.theme {
            1 => false,
            2 => true,
            _ => {
                reg_u32(w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"), w!("AppsUseLightTheme"))
                    == Some(0)
            }
        }
    }

    pub fn shots_dir(&self) -> PathBuf {
        if !self.shots_folder.is_empty() {
            return self.shots_folder.clone().into();
        }
        known_folder(&FOLDERID_Screenshots).unwrap_or_else(std::env::temp_dir)
    }

    pub fn recordings_dir(&self) -> PathBuf {
        if !self.recordings_folder.is_empty() {
            return self.recordings_folder.clone().into();
        }
        let videos = known_folder(&FOLDERID_Videos).unwrap_or_else(std::env::temp_dir);
        // Snipping Tool names the folder in the display language.
        let local = videos.join(tr("Screen Recordings", "Bildschirmaufzeichnungen"));
        if local.exists() { local } else { videos.join("Screen Recordings") }
    }
}

pub fn reg_u32(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_DWORD, None, Some((&raw mut value).cast()), Some(&mut size))
            .ok()
            .ok()?;
    }
    Some(value)
}

/// Windows' own "Use the Print screen key to open screen capture" switch, on by default.
pub fn windows_print_key_enabled() -> bool {
    reg_u32(w!("Control Panel\\Keyboard"), w!("PrintScreenKeyForSnippingEnabled")) != Some(0)
}

/// `<prefix> 2026-12-22 142530` in local time.
pub fn timestamp_name(prefix: &str) -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{prefix} {:04}-{:02}-{:02} {:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// A path in `dir` that does not exist yet.
pub fn unique_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let s = Settings { auto_save_shots: false, pen_color: 0x123456, shots_folder: "D:\\a=b".into(), ..Default::default() };
        assert_eq!(Settings::parse(&s.format()), s);
        assert_eq!(Settings::parse("junk\npen_width=x\nunknown=1"), Settings::default());
    }

    #[test]
    fn unique_path_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("mellowcap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = unique_path(&dir, "x", "png");
        std::fs::write(&a, "1").unwrap();
        assert_ne!(unique_path(&dir, "x", "png"), a);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
