//! The resident controller: shortcuts, tray icon, commands from other instances, and what
//! happens with a finished snip. Everything here runs on the UI thread unless noted.

use crate::capture::{self, Keep, Monitor, Order};
use crate::clip;
use crate::editor::{Content, Editor};
use crate::gpu::Gpu;
use crate::hdr::{self, Hdr};
use crate::hud::Hud;
use crate::image::{self, Image, Picture};
use crate::keys::{self, WM_SHORTCUT};
use crate::overlay::{self, MarkupAction, Mode, Outcome, Overlay, RecordRequest, Shape};
use crate::settings::{self, Settings, tr};
use crate::shell;
use crate::win::{self, CONTROLLER_CLASS, Create, Handler};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::*};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WM_RUN: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 3;
const TIMER_DELAY: usize = 1;
const TIMER_TRIM: usize = 2;
const TIMER_TRIM_AGAIN: usize = 3;

static CONTROLLER: AtomicIsize = AtomicIsize::new(0);

thread_local!(static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) });

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Origin {
    /// Started by a shortcut: result goes to the clipboard and a notification.
    Shortcut,
    /// Started from the editor window: result opens there.
    Editor,
}

pub struct App {
    hwnd: Cell<HWND>,
    /// `None` only while the app starts.
    gpu: RefCell<Option<Rc<Gpu>>>,
    settings: RefCell<Settings>,
    overlay: RefCell<Option<Rc<Overlay>>>,
    editors: RefCell<Vec<Rc<Editor>>>,
    hud: RefCell<Option<Rc<Hud>>>,
    quitting: Cell<bool>,
    /// The selection is being opened, which can let other messages in.
    opening: Cell<bool>,
    /// Snip waiting for its delay.
    pending: Cell<Option<(Mode, Shape, Origin)>>,
    taskbar_created: u32,
}

pub fn app() -> Option<Rc<App>> {
    APP.with(|a| a.borrow().clone())
}

fn post(message: u32, wp: usize, lp: isize) -> bool {
    let hwnd = HWND(CONTROLLER.load(Acquire) as _);
    !hwnd.is_invalid() && unsafe { PostMessageW(Some(hwnd), message, WPARAM(wp), LPARAM(lp)).is_ok() }
}

/// Runs `f` on the UI thread once the current message is done.
pub fn defer(f: impl FnOnce() + 'static) {
    let boxed: Box<Box<dyn FnOnce()>> = Box::new(Box::new(f));
    let p = Box::into_raw(boxed);
    if !post(WM_RUN, 0, p as isize) {
        drop(unsafe { Box::from_raw(p) });
    }
}

static WORK: AtomicU32 = AtomicU32::new(0);

/// Work in the background that has to be finished before the process may end.
pub struct Work;

impl Work {
    pub fn begin() -> Work {
        WORK.fetch_add(1, AcqRel);
        Work
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        WORK.fetch_sub(1, AcqRel);
    }
}

/// Screenshots whose files are still being written.
static SAVES: AtomicU32 = AtomicU32::new(0);

/// Counts one of them as written, also after a failure.
struct Saved;

impl Drop for Saved {
    fn drop(&mut self) {
        SAVES.fetch_sub(1, AcqRel);
    }
}

/// Waits until the files of all screenshots are written, but not forever.
pub fn finish_saves() {
    let deadline = Instant::now() + Duration::from_secs(5);
    while SAVES.load(Acquire) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runs `f` on the UI thread. Callable from any thread.
pub fn run_on_ui(f: impl FnOnce() + Send + 'static) {
    defer(f)
}

pub fn update_settings(f: impl FnOnce(&mut Settings)) {
    if let Some(a) = app() {
        let mut s = a.settings.borrow().clone();
        f(&mut s);
        if *a.settings.borrow() != s {
            s.save();
            *a.settings.borrow_mut() = s;
            a.refresh_shortcuts();
        }
    }
}

pub fn remember_shape(shape: Shape) {
    update_settings(|s| s.shape = match shape {
        Shape::Window => 1,
        Shape::Free => 3,
        _ => 0,
    });
}

/// Commands accepted on the command line, from other instances and through `mellowcap:`.
#[derive(Clone, PartialEq, Debug)]
pub enum Command {
    Background,
    Show,
    Snip(Mode),
    Open(PathBuf),
    Quit,
}

impl Command {
    pub fn parse(args: &[String]) -> Command {
        let Some(first) = args.first() else { return Command::Show };
        if let Some(uri) = first.strip_prefix("mellowcap:") {
            let (verb, query) = uri.split_once('?').unwrap_or((uri, ""));
            return match verb.trim_matches('/') {
                "open" => match query.strip_prefix("file=").map(shell::url_decode) {
                    Some(f) if on_drive(Path::new(&f)) => Command::Open(f.into()),
                    _ => Command::Show,
                },
                "clip" => Command::Snip(Mode::Snip),
                "record" => Command::Snip(Mode::Record),
                _ => Command::Show,
            };
        }
        match first.trim_start_matches(['-', '/']) {
            "background" => Command::Background,
            "clip" => Command::Snip(Mode::Snip),
            "record" => Command::Snip(Mode::Record),
            "text" => Command::Snip(Mode::Text),
            "color" => Command::Snip(Mode::Color),
            "quit" => Command::Quit,
            _ if Path::new(first).is_file() => {
                Command::Open(std::path::absolute(first).unwrap_or_else(|_| first.into()))
            }
            _ => Command::Show,
        }
    }
}

/// Links can come from any web page. Opening a network path from one would send the user's
/// credentials to that server.
fn on_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && path.has_root()
}

/// Hands the arguments to the running instance, if there is one.
pub fn forward(args: &[String]) -> bool {
    unsafe {
        let Ok(hwnd) = FindWindowW(CONTROLLER_CLASS, None) else { return false };
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        // This process was just started by the user, so it may pass on the foreground right.
        let _ = AllowSetForegroundWindow(pid);
        let args: Vec<String> = match Command::parse(args) {
            Command::Open(p) => vec![p.to_string_lossy().into_owned()],
            _ => args.to_vec(),
        };
        let text = args.join("\n");
        let data = COPYDATASTRUCT { dwData: 1, cbData: text.len() as u32, lpData: text.as_ptr() as _ };
        let mut result = 0;
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&raw const data as isize),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut result),
        )
        .0 != 0
    }
}

pub fn run(command: Command) -> Result<()> {
    let started = Instant::now();
    // Takes far longer than everything else here, so it runs next to it.
    struct Ready(Gpu);
    // Its objects aren't tied to a thread, they only must not be used by two at once.
    unsafe impl Send for Ready {}
    let gpu = std::thread::spawn(|| Gpu::new().map(Ready));
    clip::owner();
    let app = Rc::new(App {
        hwnd: Cell::default(),
        gpu: Default::default(),
        settings: RefCell::new(Settings::load()),
        overlay: Default::default(),
        editors: Default::default(),
        hud: Default::default(),
        quitting: Cell::new(false),
        opening: Cell::new(false),
        pending: Cell::new(None),
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
    });
    let hwnd = win::create(
        app.clone(),
        Create {
            class: CONTROLLER_CLASS,
            title: "Mellowcap",
            ex: WS_EX_TOOLWINDOW,
            style: WS_POPUP,
            rect: RECT::default(),
            parent: None,
        },
    )?;
    app.hwnd.set(hwnd);
    CONTROLLER.store(hwnd.0 as isize, Release);
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.refresh_shortcuts();
    std::thread::spawn(|| {
        keys::register_hotkey();
        if let Err(e) = keys::listen() {
            crate::log!("keyboard hook failed: {e}");
        }
    });
    app.tray(NIM_ADD);
    if let Err(e) = crate::install::register_identity() {
        crate::log!("identity registration failed: {e}");
    }
    let Ready(gpu) = gpu.join().expect("graphics devices")?;
    *app.gpu.borrow_mut() = Some(Rc::new(gpu));
    if command == Command::Background {
        let gpu = app.gpu()?;
        defer(move || {
            if let Err(e) = crate::overlay::warm_up(&gpu) {
                crate::log!("warm-up failed: {e}");
            }
            crate::layers::check_sharing(&gpu);
        });
    }
    app.execute(command);
    crate::trace!("ready in {:?}", started.elapsed());
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    app.tray(NIM_DELETE);
    app.finish_work();
    clip::close();
    Ok(())
}

impl App {
    pub fn hwnd(&self) -> HWND {
        self.hwnd.get()
    }

    pub fn settings(&self) -> Settings {
        self.settings.borrow().clone()
    }

    /// The shared GPU devices, recreated after a driver reset.
    pub fn gpu(&self) -> Result<Rc<Gpu>> {
        if let Some(gpu) = self.gpu.borrow().as_ref().filter(|g| !g.is_lost()) {
            return Ok(gpu.clone());
        }
        let gpu = Rc::new(Gpu::new()?);
        *self.gpu.borrow_mut() = Some(gpu.clone());
        Ok(gpu)
    }

    /// Completes a running recording and pending screenshots before the process ends.
    fn finish_work(&self) {
        self.quitting.set(true);
        if let Some(hud) = self.hud.borrow().as_ref() {
            hud.stop();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while WORK.load(Acquire) > 0 && Instant::now() < deadline {
            win::pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        win::pump();
    }

    fn execute(self: &Rc<Self>, command: Command) {
        match command {
            Command::Background => {}
            Command::Show => self.show_editor(Content::Keep),
            Command::Snip(mode) => self.start_snip(mode, None, 0, Origin::Shortcut),
            Command::Open(path) => self.open_file(&path),
            Command::Quit => unsafe { PostQuitMessage(0) },
        }
    }

    pub fn open_file(self: &Rc<Self>, path: &Path) {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "mkv" | "wmv" | "webm") {
            return self.show_editor(Content::Video(path.into()));
        }
        match self.gpu().and_then(|gpu| hdr::open(&gpu, path)) {
            Ok((img, path)) => self.show_editor(Content::Image(img, Some(path))),
            Err(e) => {
                crate::log!("cannot open {}: {e}", path.display());
                crate::hud::banner(tr("This file can't be opened", "Diese Datei kann nicht geöffnet werden"));
                self.show_editor(Content::Keep);
            }
        }
    }

    /// Shows an editor window with `content`, reusing the open one unless the user wants
    /// a window per snip.
    pub fn show_editor(self: &Rc<Self>, content: Content) {
        let multiple = self.settings.borrow().multiple_windows;
        let reuse = {
            let editors = self.editors.borrow();
            let fresh = !matches!(content, Content::Keep) && multiple;
            editors.iter().rev().find(|e| !fresh || e.is_empty()).cloned()
        };
        let result = match reuse {
            Some(e) => {
                e.show(content);
                Ok(())
            }
            None => Editor::open(self, content).map(|e| self.editors.borrow_mut().push(e)),
        };
        if let Err(e) = result {
            crate::log!("editor window failed: {e}");
        }
    }

    pub fn editor(&self, hwnd: HWND) -> Option<Rc<Editor>> {
        self.editors.borrow().iter().find(|e| e.hwnd() == hwnd).cloned()
    }

    pub fn editor_closed(&self, hwnd: HWND) {
        self.editors.borrow_mut().retain(|e| e.hwnd() != hwnd);
        self.trim_soon();
    }

    // --- taking a snip ---------------------------------------------------------------------

    pub fn start_snip(self: &Rc<Self>, mode: Mode, shape: Option<Shape>, delay: u32, origin: Origin) {
        if self.opening.get() || self.overlay.borrow().is_some() || mode == Mode::Record && self.hud.borrow().is_some() {
            return;
        }
        let shape = shape.unwrap_or_else(|| Shape::from_setting(self.settings.borrow().shape));
        // Replaces one that still waits, so that they never open on top of each other. Its hidden
        // editors have to come back.
        let waiting = self.pending.take();
        if waiting.is_some() {
            let _ = unsafe { KillTimer(Some(self.hwnd()), TIMER_DELAY) };
        }
        let origin = if matches!(waiting, Some((_, _, Origin::Editor))) { Origin::Editor } else { origin };
        if origin == Origin::Editor {
            for e in self.editors.borrow().iter() {
                e.hide();
            }
        }
        if delay > 0 {
            self.pending.set(Some((mode, shape, origin)));
            unsafe { SetTimer(Some(self.hwnd()), TIMER_DELAY, delay * 1000, None) };
            return;
        }
        self.snip_now(mode, shape, origin);
    }

    fn snip_now(self: &Rc<Self>, mode: Mode, shape: Shape, origin: Origin) {
        let started = Instant::now();
        self.opening.set(true);
        let own_windows = origin == Origin::Editor && !self.editors.borrow().is_empty();
        let s = self.settings();
        let keep = match origin {
            _ if !s.hdr_shots => Keep::Nothing,
            Origin::Shortcut => Keep::File,
            Origin::Editor => Keep::Colours,
        };
        // Only the editor and the border need the pixels in one piece.
        let direct = origin == Origin::Shortcut && !s.border;
        let result = self.gpu().and_then(|gpu| {
            let monitors = capture::monitors()?;
            let freeze = |monitors: &[Monitor]| {
                crate::trace!("selection shown after {:?}", started.elapsed());
                // Lets this picture have the memory of the last one.
                clip::settle();
                if own_windows {
                    // Let the compositor drop them from the screen first.
                    let _ = unsafe { DwmFlush().and_then(|_| DwmFlush()) };
                }
                let check_again = shell::toast_pending() && shell::clear_toast();
                let mut frames = capture::start_all(&gpu, monitors).finish(&gpu)?;
                for (m, frame) in monitors.iter().zip(&mut frames) {
                    // One that was only announced before may have appeared meanwhile.
                    if check_again && frame.is_some() && shell::toast_covers(m.rect) && shell::clear_toast()
                        && let Ok(again) = capture::grab(&gpu, m)
                    {
                        *frame = Some(again);
                    }
                }
                Ok(frames)
            };
            if shape == Shape::Full && mode == Mode::Snip {
                let frames: Vec<_> = freeze(&monitors)?.into_iter().flatten().collect();
                let all = frames.iter().map(|f| f.monitor.rect).reduce(capture::union).unwrap_or_default();
                self.finished(overlay::cut(&gpu, &frames, Order { rect: all, keep, direct }, None)?, origin);
                return Ok(None);
            }
            let this = self.clone();
            let done = Box::new(move |outcome| {
                this.overlay.borrow_mut().take();
                this.finished(outcome, origin);
            });
            Overlay::open(&gpu, monitors, &s, mode, shape, keep, direct, freeze, done).map(Some)
        });
        self.opening.set(false);
        match result {
            Ok(o) => *self.overlay.borrow_mut() = o,
            Err(e) => {
                crate::log!("snip failed: {e}");
                self.restore_editors();
                crate::hud::banner(tr("The screen can't be captured", "Der Bildschirm kann nicht aufgenommen werden"));
            }
        }
        crate::trace!("screen frozen after {:?}", started.elapsed());
    }

    fn restore_editors(&self) {
        for e in self.editors.borrow().iter() {
            e.show(Content::Keep);
        }
    }

    /// Frees memory once nothing was captured or closed for a while. The next snip takes a few
    /// milliseconds longer after that, so it doesn't happen between quick ones.
    fn trim_soon(&self) {
        unsafe { SetTimer(Some(self.hwnd()), TIMER_TRIM, 5000, None) };
    }

    fn finished(self: &Rc<Self>, outcome: Outcome, origin: Origin) {
        self.trim_soon();
        match outcome {
            Outcome::Cancel => {
                if origin == Origin::Editor {
                    self.restore_editors();
                }
            }
            Outcome::Image(img) => self.deliver(img, origin),
            Outcome::Shot(shot) => {
                self.copy_and_save(Arc::new(shot), true);
                // The selection closes next, and Windows holds the clipboard up meanwhile.
                clip::wait_a_moment();
            }
            Outcome::Markup(img, action) => match action {
                MarkupAction::Copy => self.deliver(img, Origin::Shortcut),
                MarkupAction::Edit => self.deliver(img, Origin::Editor),
                MarkupAction::SaveAs => {
                    if let Some(path) = save_dialog(self.hwnd(), &self.settings(), None)
                        && let Err(e) = hdr::save(&img, &path, false)
                    {
                        crate::log!("save failed: {e}");
                    }
                }
            },
            Outcome::Color(c) => {
                let text = overlay::format_color(c, self.settings.borrow().color_format);
                match shell::copy_text(self.hwnd(), &text) {
                    Ok(()) => crate::hud::banner(&format!("{} {text}", tr("Color copied:", "Farbe kopiert:"))),
                    Err(e) => crate::log!("copy failed: {e}"),
                }
                if origin == Origin::Editor {
                    self.restore_editors();
                }
            }
            Outcome::Text(img) => {
                self.extract_text(img);
                if origin == Origin::Editor {
                    self.restore_editors();
                }
            }
            Outcome::Record(request) => self.record(request),
        }
    }

    /// Copies, saves and announces a finished snip, or opens it in the editor.
    fn deliver(self: &Rc<Self>, mut img: Image, origin: Origin) {
        let s = self.settings();
        if s.border {
            img = with_border(&img, s.border_color, s.border_width);
        }
        let img = Arc::new(img);
        let saved = self.copy_and_save(img.clone(), origin == Origin::Shortcut);
        if origin == Origin::Editor {
            self.show_editor(Content::Image(Image::clone(&img), saved));
        }
    }

    /// Returns where the picture will be saved.
    fn copy_and_save(&self, img: Arc<dyn Picture>, announce: bool) -> Option<PathBuf> {
        let started = Instant::now();
        // Nothing takes less time than this, so it comes first.
        let offer = clip::offer(img.clone(), true);
        let s = self.settings();
        let stem = settings::timestamp_name("Screenshot");
        let saved = s.auto_save_shots.then(|| settings::unique_path(&s.shots_dir(), &stem, "png"));
        let result = saved.clone();
        let work = Work::begin();
        SAVES.fetch_add(1, AcqRel);
        std::thread::spawn(move || {
            let _work = work;
            let _saved = Saved;
            let png = offer.compress();
            crate::trace!("compressed after {:?}", started.elapsed());
            // Without auto save the notification still needs a file for its preview.
            if saved.is_none() && !announce {
                return;
            }
            let target = saved.clone().unwrap_or_else(|| temp_shot(&stem));
            let _ = std::fs::create_dir_all(target.parent().unwrap());
            let written = hdr::save_new(&*img, png, &target).map_err(|e| e.to_string());
            crate::trace!("saved after {:?}", started.elapsed());
            if let Err(e) = &written {
                crate::log!("save failed: {e}");
            }
            if announce {
                let copied = offer.copied();
                run_on_ui(move || announce_shot(copied, written.is_ok(), saved.is_some(), &target));
            }
        });
        result
    }

    pub fn extract_text(self: &Rc<Self>, img: Image) {
        let join = self.settings.borrow().remove_line_breaks;
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            let text = shell::recognize_text(&img).map(|l| l.join(if join { " " } else { "\r\n" }));
            run_on_ui(move || {
                let Some(a) = app() else { return };
                match text {
                    Ok(t) if !t.trim().is_empty() => match shell::copy_text(a.hwnd(), &t) {
                        Ok(()) => crate::hud::banner(tr("Text copied", "Text kopiert")),
                        Err(e) => crate::log!("copy failed: {e}"),
                    },
                    Ok(_) => crate::hud::banner(tr("There was no text detected", "Es wurde kein Text erkannt")),
                    Err(e) => {
                        crate::log!("text recognition failed: {e}");
                        crate::hud::banner(tr("Text recognition failed", "Texterkennung fehlgeschlagen"));
                    }
                }
            });
        });
    }

    // --- recording -------------------------------------------------------------------------

    fn record(self: &Rc<Self>, request: RecordRequest) {
        let s = self.settings();
        let stem = settings::timestamp_name(tr("Screen Recording", "Bildschirmaufzeichnung"));
        let dir = if s.auto_save_recordings { s.recordings_dir() } else { settings::data_dir().join("Recent") };
        let _ = std::fs::create_dir_all(&dir);
        let path = settings::unique_path(&dir, &stem, "mp4");
        let hud = self.gpu().and_then(|gpu| Hud::start(&gpu, request, path, s.dark()));
        match hud {
            Ok(h) => *self.hud.borrow_mut() = Some(h),
            Err(e) => {
                crate::log!("recording failed to start: {e}");
                crate::hud::banner(tr("Recording could not be started", "Aufzeichnung konnte nicht gestartet werden"));
                self.restore_editors();
            }
        }
    }

    /// Called by the recording controls when the file is complete or was discarded.
    pub fn recording_done(self: &Rc<Self>, result: std::result::Result<Option<PathBuf>, String>) {
        self.hud.borrow_mut().take();
        self.trim_soon();
        if self.quitting.get() {
            return;
        }
        match result {
            Ok(Some(path)) => self.show_editor(Content::Video(path)),
            Ok(None) => self.restore_editors(),
            Err(e) => {
                crate::log!("recording failed: {e}");
                crate::hud::banner(tr("Recording stopped because of a problem", "Aufzeichnung wegen eines Problems beendet"));
                self.restore_editors();
            }
        }
    }

    // --- shortcuts and tray ----------------------------------------------------------------

    fn refresh_shortcuts(&self) {
        let s = self.settings.borrow();
        keys::enable(self.hwnd(), s.take_over_shortcuts, s.print_key && settings::windows_print_key_enabled());
    }

    fn tray(&self, action: NOTIFY_ICON_MESSAGE) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd(),
            uID: 1,
            uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: win::app_icon(unsafe { GetSystemMetrics(SM_CXSMICON) }),
            ..Default::default()
        };
        for (d, s) in data.szTip.iter_mut().zip("Mellowcap".encode_utf16()) {
            *d = s;
        }
        let _ = unsafe { Shell_NotifyIconW(action, &data) };
    }

    fn tray_menu(self: &Rc<Self>) {
        let entries = [
            (1, tr("New snip\tWin+Shift+S", "Neuer Screenshot\tWin+Umschalt+S")),
            (2, tr("New recording\tWin+Shift+R", "Neue Aufzeichnung\tWin+Umschalt+R")),
            (0, ""),
            (3, tr("Open Mellowcap", "Mellowcap öffnen")),
            (4, tr("Settings", "Einstellungen")),
            (0, ""),
            (5, tr("Exit", "Beenden")),
        ];
        let choice = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (id, label) in entries {
                let flags = if id == 0 { MF_SEPARATOR } else { MF_STRING };
                let _ = AppendMenuW(menu, flags, id, &HSTRING::from(label));
            }
            let _ = SetForegroundWindow(self.hwnd());
            let p = win::cursor_pos();
            let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, self.hwnd(), None);
            let _ = DestroyMenu(menu);
            id.0
        };
        match choice {
            1 => self.start_snip(Mode::Snip, None, 0, Origin::Shortcut),
            2 => self.start_snip(Mode::Record, None, 0, Origin::Shortcut),
            3 => self.show_editor(Content::Keep),
            4 => self.show_editor(Content::Settings),
            5 => unsafe { PostQuitMessage(0) },
            _ => {}
        }
    }
}

impl Handler for App {
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_RUN => {
                let f = unsafe { Box::from_raw(lp.0 as *mut Box<dyn FnOnce()>) };
                f();
            }
            WM_SHORTCUT => {
                let mode = [Mode::Snip, Mode::Record, Mode::Text][wp.0.min(2)];
                app()?.start_snip(mode, None, 0, Origin::Shortcut);
            }
            WM_TIMER if wp.0 == TIMER_DELAY => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_DELAY) };
                if let Some((mode, shape, origin)) = self.pending.take() {
                    app()?.snip_now(mode, shape, origin);
                }
            }
            WM_TIMER if wp.0 == TIMER_TRIM || wp.0 == TIMER_TRIM_AGAIN => {
                // Restarted by every snip and closed window, so this only runs once things are quiet.
                let quiet = !self.opening.get() && self.overlay.try_borrow().is_ok_and(|o| o.is_none());
                if quiet || wp.0 == TIMER_TRIM_AGAIN {
                    let _ = unsafe { KillTimer(Some(hwnd), wp.0) };
                }
                if quiet {
                    clip::settle();
                    if let Some(gpu) = self.gpu.borrow_mut().as_mut() {
                        Gpu::trim(gpu);
                    }
                    // The driver takes a few milliseconds to notice what is free, and gives it back
                    // only when asked after that.
                    if wp.0 == TIMER_TRIM {
                        unsafe { SetTimer(Some(hwnd), TIMER_TRIM_AGAIN, 100, None) };
                    }
                }
            }
            WM_COPYDATA => {
                let data = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
                if data.dwData != 1 || data.lpData.is_null() && data.cbData != 0 {
                    return Some(LRESULT(0));
                }
                let bytes = if data.cbData == 0 {
                    &[][..]
                } else {
                    unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) }
                };
                let text = String::from_utf8_lossy(bytes).into_owned();
                let args: Vec<String> = text.split('\n').filter(|s| !s.is_empty()).map(Into::into).collect();
                // Answer the sender first, the snip may take a while.
                defer(move || {
                    if let Some(a) = app() {
                        a.execute(Command::parse(&args));
                    }
                });
                return Some(LRESULT(1));
            }
            WM_TRAY => match lp.0 as u32 & 0xffff {
                WM_LBUTTONUP => app()?.start_snip(Mode::Snip, None, 0, Origin::Shortcut),
                WM_RBUTTONUP | WM_CONTEXTMENU => app()?.tray_menu(),
                _ => {}
            },
            WM_SETTINGCHANGE => {
                self.refresh_shortcuts();
                for e in self.editors.try_borrow().ok()?.iter() {
                    e.theme_changed();
                }
            }
            WM_ENDSESSION if wp.0 != 0 => self.finish_work(),
            m if m == self.taskbar_created && m != 0 => self.tray(NIM_ADD),
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn temp_shot(stem: &str) -> PathBuf {
    let dir = settings::data_dir().join("Recent");
    // Keep the notification previews of the last snips only.
    if let Ok(list) = std::fs::read_dir(&dir) {
        let mut files: Vec<_> = list
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "png"))
            .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
            .collect();
        files.sort_unstable();
        for (_, path) in files.iter().rev().skip(40) {
            let _ = std::fs::remove_file(path);
        }
    }
    settings::unique_path(&dir, stem, "png")
}

fn announce_shot(copied: bool, ok: bool, auto_save: bool, path: &Path) {
    let title = if copied {
        tr("Screenshot copied to clipboard", "Screenshot in Zwischenablage kopiert")
    } else {
        tr("Screenshot wasn't copied", "Screenshot wurde nicht kopiert")
    };
    let body = match (ok, auto_save) {
        (false, _) => {
            tr("It could not be saved to the screenshots folder.", "Er konnte nicht im Screenshotordner gespeichert werden.")
        }
        (_, true) => tr("Automatically saved to screenshots folder.", "Automatisch im Screenshotordner gespeichert."),
        _ => tr("Select here to mark up and share.", "Zum Markieren und Teilen hier auswählen."),
    };
    let button = tr("Mark-up and share", "Markieren und teilen");
    if let Err(e) = shell::toast(title, body, ok.then_some(path), ok, ok.then_some(button)) {
        crate::log!("notification failed: {e}");
    }
}

fn with_border(img: &Image, color: u32, width: u32) -> Image {
    let mut out = Image::new(img.width + 2 * width, img.height + 2 * width);
    let px = [color as u8, (color >> 8) as u8, (color >> 16) as u8, 255];
    out.data.chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&px));
    let at = width as i32;
    out.blit(img, at, at);
    out.hdr = img.hdr.as_ref().map(|hdr| {
        if hdr.data.is_empty() {
            return Arc::new(hdr.moved(width));
        }
        let px = Image { width: 1, height: 1, data: px.to_vec(), hdr: None };
        let mut data = hdr::from_sdr(&px, hdr.white).repeat(out.data.len() / 4);
        image::blit(&mut data, out.size(), &hdr.data, img.size(), at, at);
        Arc::new(Hdr::new(hdr.white, data))
    });
    out
}

pub fn save_dialog(owner: HWND, s: &Settings, current: Option<&Path>) -> Option<PathBuf> {
    let name = current
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| settings::timestamp_name("Screenshot"));
    let folder = current.and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_else(|| s.shots_dir());
    shell::file_dialog(
        owner,
        shell::Dialog::Save {
            filters: &[
                ("PNG", "*.png"),
                ("JPEG", "*.jpg;*.jpeg;*.jpe;*.jfif"),
                ("GIF", "*.gif"),
                ("BMP", "*.bmp;*.dib"),
                ("TIFF", "*.tif;*.tiff"),
            ],
            folder,
            name,
            ext: "png",
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Source;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    #[test]
    fn commands() {
        let p = |s: &str| Command::parse(&[s.to_string()]);
        assert_eq!(Command::parse(&[]), Command::Show);
        assert_eq!(p("/clip"), Command::Snip(Mode::Snip));
        assert_eq!(p("--record"), Command::Snip(Mode::Record));
        assert_eq!(p("mellowcap:open?file=C%3A%5Ca%20b.png"), Command::Open("C:\\a b.png".into()));
        assert_eq!(p("mellowcap:"), Command::Show);
        assert_eq!(p("mellowcap:open?file=%5C%5Cserver%5Ca.png"), Command::Show);
        assert_eq!(p("mellowcap:open?file=//server/a.png"), Command::Show);
        assert_eq!(p("mellowcap:open?file=%5C%5C?%5CUNC%5Cserver%5Ca.png"), Command::Show);
        assert_eq!(p("mellowcap:open?file=a.png"), Command::Show);
        assert_eq!(p("--background"), Command::Background);
        assert_eq!(p("does-not-exist.png"), Command::Show);
    }

    #[test]
    fn border() {
        let img = with_border(&Image::new(2, 2), 0x112233, 1);
        assert_eq!((img.width, img.height), (4, 4));
        assert_eq!(img.pixel(0, 0), [0x33, 0x22, 0x11, 255]);
        assert_eq!(img.pixel(1, 1), [0, 0, 0, 0]);

        // Regions of an HDR picture move with it.
        let gpu = Gpu::new().unwrap();
        let tex = gpu.texture(2, 2, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D11_BIND_SHADER_RESOURCE).unwrap();
        let light: Vec<u16> = [1.0f32, 2.0, 9.0, 0.5].iter().flat_map(|v| [hdr::to_half(*v), 0x3c00, 0x4000, 0]).collect();
        unsafe { gpu.ctx.UpdateSubresource(&tex, 0, None, light.as_ptr().cast(), 16, 0) };
        let view = crate::gpu::srv(&gpu.d3d, &tex).unwrap();
        let samples = gpu.samples(Source { view: &view, x: 0, y: 0, w: 2, h: 2, white: Some(2.5) }, 1.0).unwrap();
        let mut one = Image { width: 2, height: 2, data: vec![255; 16], hdr: Some(Arc::new(Hdr::new(2.5, light))) };
        let want = with_border(&one, 0x112233, 3);
        one.hdr = Some(Arc::new(Hdr { white: 2.5, data: Vec::new(), parts: vec![(0, 0, Arc::new(samples))] }));
        let got = with_border(&one, 0x112233, 3);
        assert!(hdr::to_png(&got, got.hdr.as_ref().unwrap()) == hdr::to_png(&want, want.hdr.as_ref().unwrap()));
    }
}
