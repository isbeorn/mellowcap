//! Optional helper that makes the shortcuts work while an elevated window has focus. It runs
//! the keyboard hook with administrator rights, the resident process stays a normal program.
//!
//! An elevated process must not become a way for other programs to gain rights. So the helper
//! lives in Program Files, where only administrators can replace it, and it reads and writes no
//! files. A scheduled task starts it at sign-in, which avoids a prompt every time.

use crate::settings::known_folder;
use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::*;
use windows::core::*;

const TASK: PCWSTR = w!("Mellowcap helper");
const RUN: &str = "--helper";
const INSTALL: &str = "--install-helper-elevated";
const REMOVE: &str = "--remove-helper-elevated";

/// Handles the command lines that run elevated and ends the process afterwards.
pub fn run_elevated(args: &[String]) {
    let result = match (args.first().map(String::as_str), args.get(1)) {
        (Some(RUN), _) => crate::keys::listen(),
        (Some(INSTALL), Some(user)) => install_elevated(user),
        (Some(REMOVE), _) => remove_elevated(),
        _ => return,
    };
    std::process::exit(result.err().map_or(0, |e| e.code().0));
}

/// Installs or updates the helper and starts it. Windows asks for approval.
pub fn install() -> Result<()> {
    elevate(&format!("{INSTALL} {}", current_user()?))
}

/// Removes the helper, if there is one. Windows asks for approval.
pub fn remove() -> Result<()> {
    if path()?.exists() { elevate(REMOVE) } else { Ok(()) }
}

/// Runs this program elevated and waits for its result.
fn elevate(args: &str) -> Result<()> {
    let exe = HSTRING::from(std::env::current_exe()?.as_path());
    let args = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info)?;
        let mut code = 0;
        WaitForSingleObject(info.hProcess, INFINITE);
        let result = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        result?;
        match code as i32 {
            0 => Ok(()),
            e if e < 0 => Err(HRESULT(e).into()),
            _ => Err(E_FAIL.into()), // it crashed
        }
    }
}

fn path() -> Result<PathBuf> {
    let programs = known_folder(&FOLDERID_ProgramFiles).ok_or(E_FAIL)?;
    Ok(programs.join("Mellowcap\\mellowcap-helper.exe"))
}

fn install_elevated(user: &str) -> Result<()> {
    // With the password of another account, the helper would run for that account instead.
    if current_user()? != user {
        return Err(E_ACCESSDENIED.into());
    }
    let target = path()?;
    let tasks = tasks()?;
    stop(&tasks);
    std::fs::create_dir_all(target.parent().unwrap())?;
    let exe = std::env::current_exe()?;
    retry(|| std::fs::copy(&exe, &target).map(|_| ()))?;
    let task = register(&tasks, &definition(user, &target.to_string_lossy()), TASK_CREATE_OR_UPDATE.0)?;
    unsafe { task.Run(&VARIANT::default())? };
    Ok(())
}

fn remove_elevated() -> Result<()> {
    let target = path()?;
    let tasks = tasks()?;
    stop(&tasks);
    match unsafe { tasks.DeleteTask(&BSTR::from_wide(TASK.as_wide()), 0) } {
        Err(e) if e.code() != ERROR_FILE_NOT_FOUND.to_hresult() => return Err(e),
        _ => {}
    }
    if target.exists() {
        retry(|| std::fs::remove_file(&target))?;
    }
    // Only succeeds when nothing else is in it.
    let _ = std::fs::remove_dir(target.parent().unwrap());
    Ok(())
}

/// A program that was just stopped keeps its file locked for a moment.
fn retry(f: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    for _ in 0..50 {
        if f().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    f()
}

fn tasks() -> Result<ITaskFolder> {
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none)?;
        service.GetFolder(&BSTR::from("\\"))
    }
}

fn stop(tasks: &ITaskFolder) {
    unsafe {
        if let Ok(task) = tasks.GetTask(&BSTR::from_wide(TASK.as_wide())) {
            let _ = task.Stop(0);
        }
    }
}

fn register(tasks: &ITaskFolder, xml: &str, flags: i32) -> Result<IRegisteredTask> {
    let none = VARIANT::default();
    unsafe {
        tasks.RegisterTask(
            &BSTR::from_wide(TASK.as_wide()),
            &BSTR::from(xml),
            flags,
            &none,
            &none,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &none,
        )
    }
}

/// Priority 4 is the normal one. Tasks default to less, which would delay every key press.
fn definition(user: &str, exe: &str) -> String {
    let exe = exe.replace('&', "&amp;").replace('<', "&lt;");
    format!(
        r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>Makes the Mellowcap shortcuts work over administrator windows.</Description></RegistrationInfo>
<Triggers><LogonTrigger><UserId>{user}</UserId></LogonTrigger></Triggers>
<Principals><Principal id="user"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
<Settings>
<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
<Priority>4</Priority>
<RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>
</Settings>
<Actions Context="user"><Exec><Command>{exe}</Command><Arguments>{RUN}</Arguments></Exec></Actions>
</Task>"#
    )
}

/// Security identifier of the account this process runs as.
fn current_user() -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        // A SID has at most 68 bytes. The buffer is u64 to be aligned for TOKEN_USER.
        let mut buf = [0u64; 32];
        let mut size = 0;
        let result = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        result?;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_is_valid() {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
        let user = current_user().unwrap();
        assert!(user.starts_with("S-1-"));
        let tasks = tasks().unwrap();
        let check = |xml: &str| match register(&tasks, xml, TASK_VALIDATE_ONLY.0) {
            Ok(_) => S_OK,
            Err(e) => e.code(), // S_OK too, because there is no task to return
        };
        let xml = definition(&user, "C:\\Program Files\\A & B\\mellowcap-helper.exe");
        assert_eq!(check(&xml), S_OK);
        assert!(check(&xml.replace("<Priority>4", "<Priority>99")).is_err());
    }
}
