//! The shortcuts taken over from Snipping Tool, caught by a low-level keyboard hook.
//!
//! Windows hides keys typed into elevated windows from normal programs. The optional helper
//! (see `helper.rs`) therefore runs the same hook elevated. Whichever hook sees a key first
//! swallows it, so a press never counts twice.

use crate::win::{self, CONTROLLER_CLASS};
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use windows::Win32::Foundation::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// Sent to the controller window. `wParam` is 0 for a snip, 1 for a recording, 2 for text.
pub const WM_SHORTCUT: u32 = WM_APP + 2;

/// Property of the controller window that tells every hook which shortcuts are switched on.
const ENABLED: PCWSTR = w!("Mellowcap.Shortcuts");
const TAKE_OVER: usize = 1;
const PRINT_KEY: usize = 2;

static THREAD: AtomicU32 = AtomicU32::new(0);

pub fn enable(controller: HWND, take_over: bool, print_key: bool) {
    let bits = if take_over { TAKE_OVER } else { 0 } | if print_key { PRINT_KEY } else { 0 };
    unsafe {
        let _ = SetPropW(controller, ENABLED, Some(HANDLE(bits as _)));
        let thread = THREAD.load(Relaxed);
        if thread != 0 {
            let _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

/// The controller window, if the resident process runs and has all of `bits` switched on.
fn controller(bits: usize) -> Option<HWND> {
    unsafe {
        let hwnd = FindWindowW(CONTROLLER_CLASS, None).ok()?;
        (GetPropW(hwnd, ENABLED).0 as usize & bits == bits).then_some(hwnd)
    }
}

/// Catches the shortcuts until the process ends. Needs a thread of its own, so that a busy UI
/// can never delay the user's typing.
pub fn listen() -> Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(win::instance()), 0)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            match msg.message {
                WM_HOTKEY => _ = send(PRINT_KEY, 0),
                WM_APP if msg.hwnd.is_invalid() => register_hotkey(),
                _ => _ = DispatchMessageW(&msg),
            }
        }
    }
    Ok(())
}

/// Ctrl+Print Screen also works over elevated windows without the helper. Print Screen alone
/// can't be a hotkey: registering it succeeds, but Windows still opens Snipping Tool.
///
/// Belongs to the calling thread, which must go on to `listen`.
pub fn register_hotkey() {
    const ID: i32 = 1;
    unsafe {
        THREAD.store(GetCurrentThreadId(), Relaxed);
        let _ = UnregisterHotKey(None, ID);
        if controller(PRINT_KEY).is_some()
            && let Err(e) = RegisterHotKey(None, ID, MOD_CONTROL | MOD_NOREPEAT, VK_SNAPSHOT.0 as u32)
        {
            crate::log!("Ctrl+Print Screen is not available: {e}");
        }
    }
}

/// Tells the resident process about a shortcut. Returns false if it doesn't want it.
fn send(bit: usize, action: usize) -> bool {
    let Some(hwnd) = controller(bit) else { return false };
    unsafe {
        // Makes this process the source of the last input, so it may pass on the right to take
        // the foreground. The key also keeps Start from opening when the Win key is released.
        // Print Screen doesn't need that, and many apps close their tooltip at any key.
        if bit == PRINT_KEY {
            win::send_empty_mouse_event();
        } else {
            win::send_dummy_key();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        PostMessageW(Some(hwnd), WM_SHORTCUT, WPARAM(action), LPARAM(0)).is_ok()
    }
}

/// The setting a key press depends on and the action it starts.
fn shortcut(vk: VIRTUAL_KEY, win: bool, shift: bool, other: bool) -> Option<(usize, usize)> {
    match vk {
        VK_SNAPSHOT if !win && !shift && !other => Some((PRINT_KEY, 0)),
        VK_S if win && shift && !other => Some((TAKE_OVER, 0)),
        VK_R if win && shift && !other => Some((TAKE_OVER, 1)),
        VK_T if win && shift && !other => Some((TAKE_OVER, 2)),
        _ => None,
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Bitmask of the shortcut keys whose key-up must be swallowed too.
    thread_local!(static HELD: Cell<u32> = const { Cell::new(0) });
    unsafe {
        if code == HC_ACTION as i32 {
            let vk = VIRTUAL_KEY((*(lp.0 as *const KBDLLHOOKSTRUCT)).vkCode as u16);
            let bit = match vk {
                VK_S => 1,
                VK_R => 2,
                VK_T => 4,
                VK_SNAPSHOT => 8,
                _ => return CallNextHookEx(None, code, wp, lp),
            };
            let held = HELD.get();
            if matches!(wp.0 as u32, WM_KEYUP | WM_SYSKEYUP) {
                if held & bit != 0 {
                    HELD.set(held & !bit);
                    return LRESULT(1);
                }
            } else {
                if held & bit != 0 {
                    return LRESULT(1); // auto repeat
                }
                let down = |k: VIRTUAL_KEY| GetAsyncKeyState(k.0 as i32) < 0;
                let win = down(VK_LWIN) || down(VK_RWIN);
                let other = down(VK_CONTROL) || down(VK_MENU);
                if let Some((bits, action)) = shortcut(vk, win, down(VK_SHIFT), other)
                    && send(bits, action)
                {
                    HELD.set(held | bit);
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts() {
        assert_eq!(shortcut(VK_SNAPSHOT, false, false, false), Some((PRINT_KEY, 0)));
        assert_eq!(shortcut(VK_SNAPSHOT, true, false, false), None);
        assert_eq!(shortcut(VK_SNAPSHOT, false, false, true), None);
        assert_eq!(shortcut(VK_S, true, true, false), Some((TAKE_OVER, 0)));
        assert_eq!(shortcut(VK_R, true, true, false), Some((TAKE_OVER, 1)));
        assert_eq!(shortcut(VK_T, true, true, false), Some((TAKE_OVER, 2)));
        assert_eq!(shortcut(VK_S, true, true, true), None);
        assert_eq!(shortcut(VK_S, true, false, false), None);
        assert_eq!(shortcut(VK_S, false, true, false), None);
    }
}
