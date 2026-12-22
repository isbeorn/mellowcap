//! Thin window layer: one window procedure that dispatches to an `Rc<dyn Handler>`.

use std::rc::Rc;
use std::sync::Once;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

pub trait Handler {
    /// Returns `None` to fall through to `DefWindowProcW`. May be entered recursively.
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT>;
}

pub const CLASS: PCWSTR = w!("Mellowcap.Window");
pub const CONTROLLER_CLASS: PCWSTR = w!("Mellowcap.Controller");

pub fn instance() -> HINSTANCE {
    unsafe { GetModuleHandleW(None).unwrap_or_default().into() }
}

pub fn app_icon(size: i32) -> HICON {
    unsafe {
        LoadImageW(Some(instance()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .unwrap_or_default()
    }
}

fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        for name in [CLASS, CONTROLLER_CLASS] {
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: instance(),
                hIcon: app_icon(32),
                hIconSm: app_icon(16),
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassExW(&class);
        }
    });
}

pub struct Create<'a> {
    pub class: PCWSTR,
    pub title: &'a str,
    pub ex: WINDOW_EX_STYLE,
    pub style: WINDOW_STYLE,
    pub rect: RECT,
    pub parent: Option<HWND>,
}

pub fn create(handler: Rc<dyn Handler>, c: Create) -> Result<HWND> {
    register();
    let data = Box::into_raw(Box::new(handler));
    let r = c.rect;
    unsafe {
        CreateWindowExW(
            c.ex,
            c.class,
            &HSTRING::from(c.title),
            c.style,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            c.parent,
            None,
            Some(instance()),
            Some(data as *const _),
        )
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rc<dyn Handler>;
        if data.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let handler = (*data).clone();
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(data));
        }
        handler.message(hwnd, msg, wp, lp).unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp))
    }
}

pub fn mouse_pos(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32)
}

pub fn cursor_pos() -> POINT {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    p
}

pub fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut r) };
    (r.right.max(1) as u32, r.bottom.max(1) as u32)
}

pub fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

pub fn set_cursor(id: PCWSTR) {
    unsafe {
        SetCursor(LoadCursorW(None, id).ok());
    }
}

pub fn dwm_flag(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: i32) {
    let _ = unsafe { DwmSetWindowAttribute(hwnd, attribute, (&raw const value).cast(), 4) };
}

/// Presses and releases an unassigned key. Windows then treats us as the source of the last
/// input, which permits taking the foreground, and a held Win key no longer opens Start.
pub fn send_dummy_key() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0xff), dwFlags: flags, ..Default::default() } },
    };
    unsafe { SendInput(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32) };
}

/// Makes us the source of the last input like `send_dummy_key`, but no app notices it.
pub fn send_empty_mouse_event() {
    let input = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

pub fn take_foreground(hwnd: HWND) {
    unsafe {
        if !SetForegroundWindow(hwnd).as_bool() || GetForegroundWindow() != hwnd {
            send_dummy_key();
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// Processes queued messages without blocking.
pub fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
