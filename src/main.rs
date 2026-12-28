#![windows_subsystem = "windows"]

mod annot;
mod app;
mod capture;
mod clip;
mod deflate;
mod editor;
mod gpu;
mod hdr;
#[cfg(test)]
mod hdr_tests;
mod helper;
mod hud;
mod image;
mod install;
mod keys;
mod layers;
mod overlay;
mod palette;
mod player;
mod recorder;
mod settings;
mod shell;
mod toolbox;
mod ui;
mod win;

use std::io::Write;
use windows::Win32::Foundation::RECT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Console::*;
use windows::Win32::UI::HiDpi::*;
use windows::core::Result;

/// Appends a line to %LOCALAPPDATA%\Mellowcap\log.txt.
pub fn write_log(text: &str) {
    let path = settings::data_dir().join("log.txt");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {text}", settings::timestamp_name(env!("CARGO_PKG_VERSION")));
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::write_log(&format!($($t)*)) };
}

/// Timing output, enabled by setting MELLOWCAP_TRACE.
#[macro_export]
macro_rules! trace {
    ($($t:tt)*) => { if std::env::var_os("MELLOWCAP_TRACE").is_some() { $crate::write_log(&format!($($t)*)) } };
}

/// `--capture out.png [x,y,w,h]` takes a screenshot without any user interface.
fn capture_to_file(args: &[String]) -> Result<()> {
    let gpu = gpu::Gpu::new()?;
    let frames = capture::grab_all(&gpu)?;
    let mut area = frames.iter().map(|f| f.monitor.rect).reduce(capture::union).unwrap_or_default();
    if let Some(r) = args.get(1) {
        let v: Vec<i32> = r.split(',').filter_map(|v| v.trim().parse().ok()).collect();
        let [x, y, w, h] = v[..] else { return Err(windows::Win32::Foundation::E_INVALIDARG.into()) };
        area = RECT { left: x, top: y, right: x + w, bottom: y + h };
    }
    let out = args.first().ok_or(windows::Win32::Foundation::E_INVALIDARG)?;
    capture::cut(&gpu, &frames, area, capture::Keep::Nothing)?.save(std::path::Path::new(out))
}

/// The shortcuts only work while the resident process runs, so a crash must not end it for
/// good. A crash soon after the start is not retried, it would only repeat.
fn restart_after_crash() {
    let started = std::time::Instant::now();
    std::panic::set_hook(Box::new(move |info| {
        write_log(&format!("crash: {info}"));
        clip::close_after_crash();
        if started.elapsed().as_secs() >= 20
            && let Ok(exe) = std::env::current_exe()
        {
            let _ = std::process::Command::new(exe).args(["--background", RESTARTED]).spawn();
        }
    }));
}

const RESTARTED: &str = "restarted";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // First, because this part may run elevated and then must not write to the user's files,
    // not even to the log.
    helper::run_elevated(&args);
    std::panic::set_hook(Box::new(|info| write_log(&format!("crash: {info}"))));
    let console = |result: std::result::Result<String, String>| {
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        match result {
            Ok(text) => println!("{text}"),
            Err(text) => {
                eprintln!("{text}");
                std::process::exit(1);
            }
        }
    };
    match args.first().map(String::as_str) {
        Some("--capture") => {
            return console(capture_to_file(&args[1..]).map(|_| "Saved.".into()).map_err(|e| e.to_string()));
        }
        Some("--install") => {
            let result = install::install().map(|exe| {
                let _ = std::process::Command::new(&exe).arg("--background").spawn();
                format!("Installed to {}", exe.display())
            });
            return console(result.map_err(|e| e.to_string()));
        }
        Some("--install-helper") => {
            let result = helper::install().map(|_| "The shortcuts now also work over administrator windows.".into());
            return console(result.map_err(|e| e.to_string()));
        }
        Some("--remove-helper") => {
            return console(helper::remove().map(|_| "Helper removed.".into()).map_err(|e| e.to_string()));
        }
        Some("--uninstall") => {
            return console(install::uninstall().map(|_| "Uninstalled.".into()).map_err(|e| e.to_string()));
        }
        _ => {}
    }
    if args.iter().any(|a| a == RESTARTED) {
        // Give the crashed process time to go away.
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if app::forward(&args) {
        return;
    }
    let command = app::Command::parse(&args);
    if command == app::Command::Quit {
        return;
    }
    restart_after_crash();
    if let Err(e) = app::run(command) {
        write_log(&format!("start failed: {e}"));
        std::process::exit(1);
    }
}
