//! Recording controls, the frame around the recorded area, and short confirmations.

use crate::gpu::Gpu;
use crate::overlay::RecordRequest;
use crate::recorder::{self, Shared};
use crate::settings::tr;
use crate::ui::*;
use crate::win::{self, Create, Handler, mouse_pos, set_cursor};
use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ValidateRect};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const FLOATING: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_NOREDIRECTIONBITMAP.0);

const ID_STOP: u32 = 1;
const ID_PAUSE: u32 = 2;
const ID_MIC: u32 = 3;
const ID_AUDIO: u32 = 4;
const ID_DISCARD: u32 = 5;
const TIMER_CLOCK: usize = 1;
const TIMER_TIP: usize = 2;
const BAR: (f32, f32) = (318.0, 52.0);
/// Room for shadow and tooltip around the bar.
const MARGIN: f32 = 44.0;

struct Bar {
    hud: Weak<Hud>,
}

/// Click-through outline of the recorded area.
struct Outline;

impl Handler for Outline {
    fn message(&self, _: HWND, msg: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        (msg == WM_NCHITTEST).then_some(LRESULT(HTTRANSPARENT as isize))
    }
}

pub struct Hud {
    shared: Arc<Shared>,
    bar: Cell<HWND>,
    outline: Cell<HWND>,
    surface: OnceCell<Surface>,
    /// Keeps the outline picture alive.
    outline_surface: OnceCell<Surface>,
    ui: RefCell<Ui>,
    theme: Theme,
    scale: f32,
    stopping: Cell<bool>,
}

impl Hud {
    /// Starts recording and shows the controls.
    pub fn start(gpu: &Rc<Gpu>, request: RecordRequest, path: PathBuf, dark: bool) -> Result<Rc<Hud>> {
        let monitor = request.monitor.clone();
        let area = request.rect;
        let scale = monitor.scale();
        let shared = recorder::start(
            request,
            path,
            Box::new(|result| {
                crate::app::run_on_ui(move || {
                    if let Some(a) = crate::app::app() {
                        a.recording_done(result);
                    }
                });
            }),
        );
        let hud = Rc::new(Hud {
            shared,
            bar: Cell::default(),
            outline: Cell::default(),
            surface: OnceCell::new(),
            outline_surface: OnceCell::new(),
            ui: Default::default(),
            theme: Theme::new(dark),
            scale,
            stopping: Cell::new(false),
        });
        let popup = |handler: Rc<dyn Handler>, rect: RECT, ex: WINDOW_EX_STYLE| -> Result<(HWND, Surface)> {
            let hwnd = win::create(
                handler,
                Create { class: win::CLASS, title: "Mellowcap", ex, style: WS_POPUP, rect, parent: None },
            )?;
            win::dwm_flag(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0);
            // The controls must not end up in the video.
            unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)? };
            let (w, h) = ((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32);
            Ok((hwnd, Surface::new(gpu, hwnd, w, h, None)?))
        };

        let t = (2.0 * scale).round();
        let d = t as i32;
        let r = RECT { left: area.left - d, top: area.top - d, right: area.right + d, bottom: area.bottom + d };
        let (hwnd, surface) = popup(Rc::new(Outline), r, FLOATING | WS_EX_TRANSPARENT | WS_EX_LAYERED)?;
        surface.paint(1.0, |c| {
            let full = rect(0.0, 0.0, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
            c.stroke(full.inset(t / 2.0), rgb(0xe81224), t);
        })?;
        hud.outline.set(hwnd);
        let _ = hud.outline_surface.set(surface);

        let (w, h) = ((BAR.0 + 2.0 * MARGIN) * scale, (BAR.1 + 2.0 * MARGIN) * scale);
        let m = monitor.rect;
        let left = (m.left + m.right) / 2 - w as i32 / 2;
        let top = m.top + ((12.0 - MARGIN) * scale) as i32;
        let r = RECT { left, top, right: left + w as i32, bottom: top + h as i32 };
        let (hwnd, surface) = popup(Rc::new(Bar { hud: Rc::downgrade(&hud) }), r, FLOATING)?;
        hud.bar.set(hwnd);
        let _ = hud.surface.set(surface);
        hud.paint();
        unsafe {
            let _ = ShowWindow(hud.outline.get(), SW_SHOWNOACTIVATE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(Some(hwnd), TIMER_CLOCK, 200, None);
        }
        Ok(hud)
    }

    fn bar_rect(&self) -> Rect {
        rect(MARGIN, MARGIN, BAR.0, BAR.1)
    }

    fn paint(&self) {
        let Some(surface) = self.surface.get() else { return };
        let t = &self.theme;
        let result = surface.paint(self.scale, |c| {
            let ui = &mut *self.ui.borrow_mut();
            ui.begin();
            let r = self.bar_rect();
            c.panel(r, 8.0, t);
            ui.block(r);
            let y = r.y + 6.0;
            let mut x = r.x + 6.0;
            let paused = self.shared.clock.is_paused();
            let busy = self.stopping.get();
            let look = |on: bool| if busy { Look::Disabled } else if on { Look::Checked } else { Look::Subtle };
            let (glyph, tip) = if paused {
                (icon::PLAY, tr("Resume recording", "Aufzeichnung fortsetzen"))
            } else {
                (icon::PAUSE, tr("Pause recording", "Aufzeichnung anhalten"))
            };
            ui.icon_button(c, t, ID_PAUSE, rect(x, y, 40.0, 40.0), glyph, look(false), tip);
            x += 44.0;
            let stop = rect(x, y, 40.0, 40.0);
            let tip = tr("Stop recording", "Aufzeichnung beenden");
            ui.control(c, t, ID_STOP, stop, look(false), tip);
            c.icon('\u{e73b}', stop, 16.0, if busy { t.text.alpha(0.36) } else { rgb(0xe81224) });
            x += 44.0;
            let secs = self.shared.clock.now().unwrap_or(0) / 10_000_000;
            let text = if busy {
                tr("Saving", "Speichern").to_string()
            } else if secs >= 3600 {
                format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
            } else {
                format!("{:02}:{:02}", secs / 60, secs % 60)
            };
            let color = if paused { t.text2 } else { t.text };
            c.text(&text, rect(x, y, 80.0, 40.0), STRONG, color, Align::Center);
            x += 84.0;
            c.fill(rect(x, r.y + 12.0, 1.0, 28.0), t.border);
            x += 5.0;
            let mic = self.shared.mic.load(Relaxed);
            let (glyph, tip) = if mic {
                (icon::MIC, tr("Mute microphone", "Mikrofon stummschalten"))
            } else {
                (icon::MIC_OFF, tr("Turn on microphone", "Mikrofon einschalten"))
            };
            ui.icon_button(c, t, ID_MIC, rect(x, y, 40.0, 40.0), glyph, look(mic), tip);
            x += 42.0;
            let audio = self.shared.audio.load(Relaxed);
            let (glyph, tip) = if audio {
                (icon::VOLUME, tr("Mute system audio", "Systemaudio stummschalten"))
            } else {
                (icon::MUTE, tr("Turn on system audio", "Systemaudio einschalten"))
            };
            ui.icon_button(c, t, ID_AUDIO, rect(x, y, 40.0, 40.0), glyph, look(audio), tip);
            x += 44.0;
            c.fill(rect(x, r.y + 12.0, 1.0, 28.0), t.border);
            x += 5.0;
            let tip = tr("Discard recording", "Aufzeichnung verwerfen");
            ui.icon_button(c, t, ID_DISCARD, rect(x, y, 40.0, 40.0), icon::DELETE, look(false), tip);
            ui.tooltip(c, t, rect(0.0, 0.0, BAR.0 + 2.0 * MARGIN, BAR.1 + 2.0 * MARGIN));
        });
        if let Err(e) = result {
            crate::log!("recording controls failed: {e}");
        }
    }

    pub fn stop(&self) {
        self.command(ID_STOP);
    }

    fn command(&self, id: u32) {
        if self.stopping.get() {
            return;
        }
        let s = &self.shared;
        match id {
            ID_PAUSE => s.clock.set_paused(!s.clock.is_paused()),
            ID_MIC => drop(s.mic.fetch_xor(true, Relaxed)),
            ID_AUDIO => drop(s.audio.fetch_xor(true, Relaxed)),
            ID_STOP | ID_DISCARD => {
                s.discard.store(id == ID_DISCARD, Release);
                s.stop.store(true, Release);
                self.stopping.set(true);
                let _ = unsafe { ShowWindow(self.outline.get(), SW_HIDE) };
            }
            _ => {}
        }
        self.paint();
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        self.shared.stop.store(true, Release);
        for h in [self.bar.get(), self.outline.get()] {
            if !h.is_invalid() {
                let _ = unsafe { DestroyWindow(h) };
            }
        }
    }
}

impl Handler for Bar {
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let hud = self.hud.upgrade()?;
        let at = || {
            let (x, y) = mouse_pos(lp);
            (x as f32 / hud.scale, y as f32 / hud.scale)
        };
        match msg {
            WM_PAINT => {
                let _ = unsafe { ValidateRect(Some(hwnd), None) };
                hud.paint();
            }
            WM_NCHITTEST => {
                // Only the bar itself takes the mouse, not the transparent margin.
                let (x, y) = mouse_pos(lp);
                let mut r = RECT::default();
                let _ = unsafe { GetWindowRect(hwnd, &mut r) };
                let p = ((x - r.left) as f32 / hud.scale, (y - r.top) as f32 / hud.scale);
                let inside = hud.bar_rect().contains(p.0, p.1);
                return Some(LRESULT(if inside { HTCLIENT as isize } else { HTTRANSPARENT as isize }));
            }
            WM_MOUSEACTIVATE => return Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_MOUSEMOVE => {
                let (x, y) = at();
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                };
                let _ = unsafe { TrackMouseEvent(&mut track) };
                if hud.ui.borrow_mut().mouse_move(x, y) {
                    unsafe { SetTimer(Some(hwnd), TIMER_TIP, 600, None) };
                    hud.paint();
                }
            }
            WM_MOUSELEAVE => {
                hud.ui.borrow_mut().mouse_leave();
                hud.paint();
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = at();
                hud.ui.borrow_mut().mouse_down(x, y);
                hud.paint();
            }
            WM_LBUTTONUP => {
                let (x, y) = at();
                let id = hud.ui.borrow_mut().mouse_up(x, y);
                hud.command(id.unwrap_or(0));
            }
            WM_SETCURSOR => {
                set_cursor(IDC_ARROW);
                return Some(LRESULT(1));
            }
            WM_TIMER if wp.0 == TIMER_CLOCK => hud.paint(),
            WM_TIMER if wp.0 == TIMER_TIP => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_TIP) };
                if hud.ui.borrow_mut().show_tip() {
                    hud.paint();
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

// --- confirmation banner -------------------------------------------------------------------

struct Banner {
    surface: OnceCell<Surface>,
}

thread_local!(static BANNER: Cell<HWND> = Cell::new(HWND::default()));

impl Handler for Banner {
    fn message(&self, hwnd: HWND, msg: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_TIMER | WM_LBUTTONUP => {
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            WM_NCDESTROY => {
                BANNER.with(|b| {
                    if b.get() == hwnd {
                        b.set(HWND::default());
                    }
                });
                return None;
            }
            WM_PAINT => {
                let _ = unsafe { ValidateRect(Some(hwnd), None) };
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

/// Shows a short message at the top of the monitor with the mouse.
pub fn banner(text: &str) {
    if let Err(e) = show_banner(text) {
        crate::log!("banner failed: {e}");
    }
}

fn show_banner(text: &str) -> Result<()> {
    let Some(app) = crate::app::app() else { return Ok(()) };
    let gpu = app.gpu()?;
    unsafe {
        let monitor = MonitorFromPoint(win::cursor_pos(), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dpi, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let scale = dpi as f32 / 96.0;
        let utf16: Vec<u16> = text.encode_utf16().collect();
        // Generous estimate, the text is centred inside.
        let width = (utf16.len() as f32 * 7.6 + 60.0).clamp(160.0, 520.0);
        let (w, h) = (((width + 24.0) * scale) as i32, (68.0 * scale) as i32);
        let m = info.rcWork;
        let left = (m.left + m.right - w) / 2;
        let r = RECT { left, top: m.top + 6, right: left + w, bottom: m.top + 6 + h };
        let old = BANNER.with(|b| b.replace(HWND::default()));
        if !old.is_invalid() {
            let _ = DestroyWindow(old);
        }
        let banner = Rc::new(Banner { surface: OnceCell::new() });
        let hwnd = win::create(
            banner.clone(),
            Create { class: win::CLASS, title: "Mellowcap", ex: FLOATING, style: WS_POPUP, rect: r, parent: None },
        )?;
        win::dwm_flag(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0);
        // It may still be visible when the next capture starts.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let theme = Theme::new(app.settings().dark());
        let surface = Surface::new(&gpu, hwnd, w as u32, h as u32, None)?;
        surface.paint(scale, |c| {
            let panel = rect(12.0, 10.0, width, 44.0);
            c.panel(panel, 8.0, &theme);
            c.text(text, panel, BODY, theme.text, Align::Center);
        })?;
        let _ = banner.surface.set(surface);
        BANNER.with(|b| b.set(hwnd));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, 2200, None);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    Ok(())
}
