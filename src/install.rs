//! Per-user registration with Windows. Nothing here needs administrator rights.

use crate::settings::{data_dir, local_app_data, tr};
use crate::shell::AUMID;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::*;
use windows::core::*;

const CLASSES: &str = "Software\\Classes";
const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const UNINSTALL: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Mellowcap";
/// System.AppUserModel.ID
const PKEY_AUMID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

fn set(key: &str, name: &str, value: &str) -> Result<()> {
    let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            data.len() as u32 * 2,
        )
        .ok()
    }
}

fn get(key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some(String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]))
}

fn remove_tree(key: &str) {
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
}

fn quoted(exe: &Path, args: &str) -> String {
    format!("\"{}\"{}{args}", exe.display(), if args.is_empty() { "" } else { " " })
}

/// The 256 pixel icon, a PNG file, from the resources of the exe.
fn picture() -> Result<&'static [u8]> {
    use windows::Win32::System::LibraryLoader::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let load = |name: PCWSTR, kind: PCWSTR| -> Result<&'static [u8]> {
            let found = FindResourceW(None, name, kind);
            if found.is_invalid() {
                return Err(Error::from_thread());
            }
            let data = LockResource(LoadResource(None, found)?);
            Ok(std::slice::from_raw_parts(data.cast(), SizeofResource(None, found) as usize))
        };
        let group = load(PCWSTR(1 as _), RT_GROUP_ICON)?;
        let id = LookupIconIdFromDirectoryEx(group.as_ptr(), true, 256, 256, LR_DEFAULTCOLOR);
        load(PCWSTR(id as usize as _), RT_ICON)
    }
}

/// Registers the notification sender and the `mellowcap:` protocol for this executable.
/// An installed copy keeps precedence over a portable one.
pub fn register_identity() -> Result<()> {
    unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(AUMID))? };
    let exe = std::env::current_exe()?;
    let installed = install_path();
    let owner = if exe != installed && installed.exists() { installed } else { exe };
    let icon = data_dir().join("icon.png");
    let picture = picture()?;
    if std::fs::read(&icon).ok().as_deref() != Some(picture) {
        std::fs::write(&icon, picture)?;
    }
    let id = format!("{CLASSES}\\AppUserModelId\\{AUMID}");
    let protocol = format!("{CLASSES}\\mellowcap");
    let command = quoted(&owner, "\"%1\"");
    if get(&format!("{protocol}\\shell\\open\\command"), "").as_deref() == Some(&command)
        && get(&id, "DisplayName").is_some()
        && get(&id, "IconUri").as_deref() == icon.to_str()
    {
        return Ok(());
    }
    set(&id, "DisplayName", "Mellowcap")?;
    set(&id, "IconUri", &icon.to_string_lossy())?;
    set(&protocol, "", "URL:Mellowcap")?;
    set(&protocol, "URL Protocol", "")?;
    set(&format!("{protocol}\\shell\\open\\command"), "", &command)
}

fn install_path() -> PathBuf {
    local_app_data().join("Programs\\Mellowcap\\mellowcap.exe")
}

fn shortcut_path() -> PathBuf {
    let roaming = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    roaming.join("Microsoft\\Windows\\Start Menu\\Programs\\Mellowcap.lnk")
}

fn create_shortcut(exe: &Path) -> Result<()> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe))?;
        link.SetDescription(&HSTRING::from(tr("Capture, mark up and share your screen", "Bildschirm aufnehmen, markieren und teilen")))?;
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AUMID, &PROPVARIANT::from(AUMID))?;
        store.Commit()?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut_path().as_path()), true)
    }
}

/// Copies the program to the user's profile and registers it: Start menu, start at sign-in,
/// notifications, `mellowcap:` links, "Open with" for images, and an entry in Installed apps.
pub fn install() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let target = install_path();
    stop_running();
    std::fs::create_dir_all(target.parent().unwrap())?;
    if exe != target {
        std::fs::copy(&exe, &target)?;
    }
    register_identity()?;
    create_shortcut(&target)?;
    set(RUN, "Mellowcap", &quoted(&target, "--background"))?;
    let app = format!("{CLASSES}\\Applications\\mellowcap.exe");
    set(&app, "FriendlyAppName", "Mellowcap")?;
    set(&format!("{app}\\shell\\open\\command"), "", &quoted(&target, "\"%1\""))?;
    for ext in ["png", "jpg", "jpeg", "bmp", "gif", "tif", "tiff", "webp", "jxr", "mp4"] {
        set(&format!("{app}\\SupportedTypes"), &format!(".{ext}"), "")?;
    }
    set(UNINSTALL, "DisplayName", "Mellowcap")?;
    set(UNINSTALL, "DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    set(UNINSTALL, "DisplayIcon", &target.to_string_lossy())?;
    set(UNINSTALL, "Publisher", "Mellowcap")?;
    set(UNINSTALL, "InstallLocation", &target.parent().unwrap().to_string_lossy())?;
    set(UNINSTALL, "UninstallString", &quoted(&target, "--uninstall"))?;
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(target)
}

/// Removes everything `install` created, and the helper. Settings, screenshots and recordings
/// stay.
pub fn uninstall() -> Result<()> {
    crate::helper::remove()?;
    stop_running();
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN), w!("Mellowcap")) };
    remove_tree(UNINSTALL);
    remove_tree(&format!("{CLASSES}\\Applications\\mellowcap.exe"));
    remove_tree(&format!("{CLASSES}\\mellowcap"));
    remove_tree(&format!("{CLASSES}\\AppUserModelId\\{AUMID}"));
    let _ = std::fs::remove_file(shortcut_path());
    let target = install_path();
    let folder = target.parent().unwrap();
    if target.exists() && std::fs::remove_file(&target).is_err() {
        // A running program cannot delete itself: finish once this process has exited.
        let script = format!("ping -n 3 127.0.0.1 >nul & del /q \"{}\" & rd \"{}\"", target.display(), folder.display());
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd").raw_arg("/c").raw_arg(script).creation_flags(0x0800_0000).spawn()?;
    } else {
        // Only succeeds when nothing else is in it.
        let _ = std::fs::remove_dir(folder);
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

/// Asks a running instance to exit and waits for it.
fn stop_running() {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    if crate::app::forward(&["--quit".into()]) {
        for _ in 0..50 {
            if unsafe { FindWindowW(crate::win::CONTROLLER_CLASS, None).is_err() } {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // The process needs a moment after its window is gone to release the file.
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
