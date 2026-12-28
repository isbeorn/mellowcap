//! The main window: new snips, markup, video playback and settings.

use crate::annot::{Annotator, Pt, Tool, snap, upload};
use crate::app::{self, App, Origin};
use crate::clip;
use crate::gpu::Gpu;
use crate::hdr;
use crate::image::Image;
use crate::overlay::{Mode, Shape};
use crate::player::{self, Player};
use crate::settings::{self, Settings, tr};
use crate::shell::{self, Dialog};
use crate::toolbox;
use crate::ui::*;
use crate::win::{self, Create, Handler, mouse_pos, set_cursor};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    ScreenToClient, ValidateRect,
};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;
use windows_numerics::Matrix3x2;

pub enum Content {
    /// Bring the window up with whatever it shows.
    Keep,
    Settings,
    Image(Image, Option<PathBuf>),
    Video(PathBuf),
}

#[derive(Clone, Copy, PartialEq)]
enum Popup {
    None,
    Shape,
    Delay,
    More,
    Style,
    MarkShapes,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Mark,
    Pan(f32, f32),
    /// Edges of the crop frame that follow the mouse, or the whole frame.
    Crop([bool; 4], Pt),
    Seek,
    TrimStart,
    TrimEnd,
}

struct Video {
    player: Player,
    path: PathBuf,
    trim: Option<(f64, f64)>,
    /// Paused by a drag on the timeline and resumed afterwards.
    resume: bool,
}

struct State {
    marks: Option<Annotator>,
    video: Option<Video>,
    /// File behind the picture.
    path: Option<PathBuf>,
    settings_page: bool,
    scroll: f32,
    scroll_max: f32,
    ui: Ui,
    popup: Popup,
    mode: Mode,
    shape: Shape,
    delay: u32,
    /// Physical pixels per image pixel, `None` = fit to window.
    zoom: Option<f32>,
    /// Image offset from the centred position in physical pixels.
    pan: (f32, f32),
    crop: Option<Rect>,
    drag: Drag,
    mouse: (f32, f32),
    note: Option<String>,
    busy: Option<String>,
    copied_revision: u64,
    saved_revision: u64,
    base_bitmap: Option<(*const Image, ID2D1Bitmap1)>,
}

pub struct Editor {
    app: Weak<App>,
    hwnd: Cell<HWND>,
    scale: Cell<f32>,
    surface: RefCell<Option<Surface>>,
    theme: Cell<Theme>,
    st: RefCell<State>,
}

const NEW: u32 = 1;
const MODE_SNIP: u32 = 2;
const MODE_RECORD: u32 = 3;
const SHAPE: u32 = 4;
const DELAY: u32 = 5;
const OCR: u32 = 6;
const SAVE: u32 = 7;
const COPY: u32 = 8;
const SHARE: u32 = 9;
const MORE: u32 = 10;
const ZOOM_FIT: u32 = 11;
const CROP_OK: u32 = 12;
const CROP_CANCEL: u32 = 13;
const BACK: u32 = 14;
const PLAY: u32 = 15;
const SEEK: u32 = 16;
const MUTE: u32 = 17;
const TRIM: u32 = 18;
const TRIM_OK: u32 = 19;
const SHAPE_ITEM: u32 = 20;
const DELAY_ITEM: u32 = 30;
const OPEN: u32 = 40;
const PAINT: u32 = 41;
const PRINT: u32 = 42;
const ROTATE: u32 = 43;
const FOLDER: u32 = 44;
const SETTINGS: u32 = 45;
const GIF_HIGH: u32 = 46;
const GIF_LOW: u32 = 47;
const DELETE: u32 = 48;
const OPT: u32 = 60;

const BAR: f32 = 48.0;
const TIMELINE: f32 = 64.0;
const TIMER_TIP: usize = 1;
const TIMER_VIDEO: usize = 2;
const TIMER_COPY: usize = 3;
const TIMER_NOTE: usize = 4;
const DELAYS: [u32; 4] = [0, 3, 5, 10];

impl Editor {
    pub fn open(app: &Rc<App>, content: Content) -> Result<Rc<Editor>> {
        let s = app.settings();
        let editor = Rc::new(Editor {
            app: Rc::downgrade(app),
            hwnd: Cell::default(),
            scale: Cell::new(1.0),
            surface: Default::default(),
            theme: Cell::new(Theme::new(s.dark())),
            st: RefCell::new(State {
                marks: None,
                video: None,
                path: None,
                settings_page: false,
                scroll: 0.0,
                scroll_max: 0.0,
                ui: Ui::default(),
                popup: Popup::None,
                mode: Mode::Snip,
                shape: Shape::from_setting(s.shape),
                delay: 0,
                zoom: None,
                pan: (0.0, 0.0),
                crop: None,
                drag: Drag::None,
                mouse: (0.0, 0.0),
                note: None,
                busy: None,
                copied_revision: 0,
                saved_revision: 0,
                base_bitmap: None,
            }),
        });
        let (work, scale) = work_area(None);
        let (w, h) = ((980.0 * scale) as i32, (620.0 * scale) as i32);
        let (x, y) = ((work.left + work.right - w) / 2, (work.top + work.bottom - h) / 2);
        let hwnd = win::create(
            editor.clone(),
            Create {
                class: win::CLASS,
                title: "Mellowcap",
                ex: WS_EX_NOREDIRECTIONBITMAP,
                style: WS_OVERLAPPEDWINDOW,
                rect: RECT { left: x, top: y, right: x + w, bottom: y + h },
                parent: None,
            },
        )?;
        editor.hwnd.set(hwnd);
        editor.scale.set(unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0);
        editor.apply_theme();
        unsafe { DragAcceptFiles(hwnd, true) };
        editor.create_surface(&app.gpu()?)?;
        editor.show(content);
        Ok(editor)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd.get()
    }

    pub fn is_empty(&self) -> bool {
        let st = self.st.borrow();
        st.marks.is_none() && st.video.is_none()
    }

    fn create_surface(&self, gpu: &Rc<Gpu>) -> Result<()> {
        let (w, h) = win::client_size(self.hwnd());
        self.st.borrow_mut().base_bitmap = None;
        // The old swap chain must be gone before the window gets a new one.
        self.surface.borrow_mut().take();
        *self.surface.borrow_mut() = Some(Surface::new(gpu, self.hwnd(), w, h, None)?);
        Ok(())
    }

    fn apply_theme(&self) {
        let hwnd = self.hwnd();
        win::dwm_flag(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, self.theme.get().dark as i32);
        win::dwm_flag(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_MAINWINDOW.0);
        let all = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &all) };
    }

    pub fn theme_changed(&self) {
        let Some(app) = self.app.upgrade() else { return };
        self.theme.set(Theme::new(app.settings().dark()));
        self.apply_theme();
        self.redraw();
    }

    pub fn hide(&self) {
        win::dwm_flag(self.hwnd(), DWMWA_TRANSITIONS_FORCEDISABLED, 1);
        if let Some(v) = &self.st.borrow().video {
            v.player.pause();
        }
        let _ = unsafe { ShowWindow(self.hwnd(), SW_HIDE) };
    }

    pub fn show(&self, content: Content) {
        let hwnd = self.hwnd();
        let settings = self.settings();
        {
            let st = &mut *self.st.borrow_mut();
            st.popup = Popup::None;
            match content {
                Content::Keep => {}
                Content::Settings => {
                    st.settings_page = true;
                    st.scroll = 0.0;
                }
                Content::Image(img, path) => {
                    st.reset();
                    self.fit_window(img.width, img.height);
                    st.marks = Some(Annotator::new(img, &settings));
                    st.path = path;
                }
                Content::Video(path) => {
                    st.reset();
                    st.mode = Mode::Record;
                    match Player::open(&path) {
                        Ok(player) => {
                            st.path = Some(path.clone());
                            st.video = Some(Video { player, path, trim: None, resume: false });
                            unsafe { SetTimer(Some(hwnd), TIMER_VIDEO, 15, None) };
                        }
                        Err(e) => {
                            crate::log!("playback failed: {e}");
                            st.note = Some(player::error_text().into());
                        }
                    }
                }
            }
        }
        self.update_title();
        unsafe {
            let cmd = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            self.paint();
            let _ = ShowWindow(hwnd, cmd);
        }
        win::dwm_flag(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, 0);
        win::take_foreground(hwnd);
        self.redraw();
    }

    fn update_title(&self) {
        let title = match &self.st.borrow().path {
            Some(p) => format!("{} - Mellowcap", p.file_name().unwrap_or_default().to_string_lossy()),
            None => "Mellowcap".into(),
        };
        let _ = unsafe { SetWindowTextW(self.hwnd(), &HSTRING::from(title)) };
    }

    /// Grows or shrinks a normal window so that the picture fits at full size if possible.
    fn fit_window(&self, w: u32, h: u32) {
        let hwnd = self.hwnd();
        unsafe {
            if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return;
            }
            let (work, _) = work_area(Some(hwnd));
            let s = self.scale.get();
            let mut frame = RECT::default();
            let mut outer = RECT::default();
            let _ = GetWindowRect(hwnd, &mut outer);
            let _ = GetClientRect(hwnd, &mut frame);
            let extra = (outer.right - outer.left - frame.right, outer.bottom - outer.top - frame.bottom);
            let want_w = (w as f32 + 64.0 * s).max(self.min_width() * s) as i32 + extra.0;
            let want_h = (h as f32 + (BAR + 48.0) * s).max(520.0 * s) as i32 + extra.1;
            let ww = want_w.min((work.right - work.left) * 9 / 10);
            let wh = want_h.min((work.bottom - work.top) * 9 / 10);
            let x = (outer.left + outer.right - ww) / 2;
            let y = (outer.top + outer.bottom - wh) / 2;
            let x = x.clamp(work.left, work.right - ww);
            let y = y.clamp(work.top, work.bottom - wh);
            let _ = SetWindowPos(hwnd, None, x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn min_width(&self) -> f32 {
        330.0 + toolbox::width(true) + 302.0
    }

    fn settings(&self) -> Settings {
        self.app.upgrade().map(|a| a.settings()).unwrap_or_default()
    }

    fn redraw(&self) {
        let _ = unsafe { InvalidateRect(Some(self.hwnd()), None, false) };
    }

    fn note(&self, text: &str) {
        self.st.borrow_mut().note = Some(text.into());
        unsafe { SetTimer(Some(self.hwnd()), TIMER_NOTE, 2000, None) };
        self.redraw();
    }

    // --- geometry --------------------------------------------------------------------------

    /// Client size in device independent pixels.
    fn client(&self) -> Rect {
        let (w, h) = win::client_size(self.hwnd());
        rect(0.0, 0.0, w as f32 / self.scale.get(), h as f32 / self.scale.get())
    }

    /// Picture area in physical pixels.
    fn canvas(&self, video: bool) -> Rect {
        let s = self.scale.get();
        let c = self.client();
        let bottom = if video { TIMELINE } else { 0.0 };
        rect(0.0, BAR * s, c.w * s, (c.h - BAR - bottom).max(1.0) * s)
    }

    /// Maps picture pixels to physical window pixels.
    fn view(&self, st: &State, w: f32, h: f32) -> Matrix3x2 {
        let a = self.canvas(st.video.is_some());
        let m = 16.0 * self.scale.get();
        let fit = ((a.w - 2.0 * m) / w).min((a.h - 2.0 * m) / h).clamp(0.01, 1.0);
        let z = st.zoom.unwrap_or(fit);
        let (cx, cy) = a.center();
        Matrix3x2 {
            M11: z,
            M12: 0.0,
            M21: 0.0,
            M22: z,
            M31: (cx - w * z / 2.0 + st.pan.0).round(),
            M32: (cy - h * z / 2.0 + st.pan.1).round(),
        }
    }

    fn image_view(&self, st: &State) -> Option<Matrix3x2> {
        let b = st.marks.as_ref()?.base();
        Some(self.view(st, b.width as f32, b.height as f32))
    }

    fn zoom_to(&self, z: f32, at: (f32, f32)) {
        let st = &mut *self.st.borrow_mut();
        let Some(m) = self.image_view(st) else { return };
        let p = to_image(&m, at);
        st.zoom = Some(z.clamp(0.05, 16.0));
        let n = self.image_view(st).unwrap();
        // Keep the picture point under the mouse in place.
        st.pan.0 += at.0 - (p.0 * n.M11 + n.M31);
        st.pan.1 += at.1 - (p.1 * n.M22 + n.M32);
    }

    /// Keeps the picture in sight: it only moves along an axis on which it doesn't fit.
    fn clamp_pan(&self, st: &mut State) {
        let Some(base) = st.marks.as_ref().map(|a| (a.base().width as f32, a.base().height as f32)) else { return };
        let z = self.view(st, base.0, base.1).M11;
        let a = self.canvas(false);
        let m = 16.0 * self.scale.get();
        let limit = |size: f32, room: f32| ((size * z + 2.0 * m - room) / 2.0).max(0.0);
        let (x, y) = (limit(base.0, a.w), limit(base.1, a.h));
        st.pan = (st.pan.0.clamp(-x, x), st.pan.1.clamp(-y, y));
    }

    // --- commands --------------------------------------------------------------------------

    fn command(&self, id: u32) {
        let Some(app) = self.app.upgrade() else { return };
        let popup = std::mem::replace(&mut self.st.borrow_mut().popup, Popup::None);
        let toggle = |p: Popup| {
            if popup != p {
                self.st.borrow_mut().popup = p;
            }
        };
        match id {
            NEW => {
                if self.confirm_discard() {
                    let (mode, shape, delay) = {
                        let st = self.st.borrow();
                        (st.mode, st.shape, st.delay)
                    };
                    app::defer(move || app.start_snip(mode, Some(shape), delay, Origin::Editor));
                }
            }
            MODE_SNIP | MODE_RECORD => {
                let mut st = self.st.borrow_mut();
                st.mode = if id == MODE_SNIP { Mode::Snip } else { Mode::Record };
                if st.mode == Mode::Record && st.shape == Shape::Free {
                    st.shape = Shape::Rect;
                }
            }
            SHAPE => toggle(Popup::Shape),
            DELAY => toggle(Popup::Delay),
            MORE => toggle(Popup::More),
            i if (SHAPE_ITEM..SHAPE_ITEM + 4).contains(&i) => {
                let shape = [Shape::Rect, Shape::Window, Shape::Full, Shape::Free][(i - SHAPE_ITEM) as usize];
                self.st.borrow_mut().shape = shape;
                if shape != Shape::Full {
                    app::remember_shape(shape);
                }
            }
            i if (DELAY_ITEM..DELAY_ITEM + 4).contains(&i) => {
                self.st.borrow_mut().delay = DELAYS[(i - DELAY_ITEM) as usize];
            }
            OCR => {
                if let Some(img) = self.export() {
                    app.extract_text(img);
                }
            }
            SAVE => self.save(),
            COPY => self.copy(true),
            SHARE => self.share(),
            DELETE => self.delete(),
            ZOOM_FIT => {
                let mut st = self.st.borrow_mut();
                st.zoom = None;
                st.pan = (0.0, 0.0);
            }
            CROP_OK => {
                let st = &mut *self.st.borrow_mut();
                if let (Some(r), Some(a)) = (st.crop.take(), st.marks.as_mut()) {
                    let (w, h) = (a.base().width, a.base().height);
                    let s = snap(r, w, h);
                    if s.right > s.left && s.bottom > s.top && (s.right - s.left, s.bottom - s.top) != (w as i32, h as i32)
                    {
                        a.crop(
                            s.left as u32,
                            s.top as u32,
                            (s.right - s.left) as u32,
                            (s.bottom - s.top) as u32,
                        );
                    }
                }
                st.zoom = None;
                st.pan = (0.0, 0.0);
            }
            CROP_CANCEL => self.st.borrow_mut().crop = None,
            toolbox::CROP => {
                let st = &mut *self.st.borrow_mut();
                if let Some(a) = st.marks.as_mut() {
                    a.set_tool(Tool::Select);
                    let b = a.base();
                    st.crop = Some(rect(0.0, 0.0, b.width as f32, b.height as f32));
                    st.zoom = None;
                    st.pan = (0.0, 0.0);
                }
            }
            BACK => self.st.borrow_mut().settings_page = false,
            SETTINGS => {
                let mut st = self.st.borrow_mut();
                st.settings_page = true;
                st.scroll = 0.0;
            }
            OPEN => {
                if self.confirm_discard()
                    && let Some(p) = shell::file_dialog(
                        self.hwnd(),
                        Dialog::Open {
                            filters: &[
                                (
                                    tr("Images and videos", "Bilder und Videos"),
                                    "*.png;*.jpg;*.jpeg;*.jpe;*.jfif;*.bmp;*.dib;*.gif;*.tif;*.tiff;*.webp;*.jxr;*.wdp;*.ico;*.heic;*.mp4;*.mov;*.wmv;*.mkv",
                                ),
                                (tr("All files", "Alle Dateien"), "*.*"),
                            ],
                        },
                    )
                {
                    app::defer(move || app.open_file(&p));
                }
            }
            PAINT => {
                if let Some(p) = self.working_file() {
                    shell::open_with_shell("mspaint.exe", &format!("\"{}\"", p.display()), w!("open"));
                }
            }
            PRINT => {
                if let Some(p) = self.working_file() {
                    shell::open_with_shell(&p.to_string_lossy(), "", w!("print"));
                }
            }
            ROTATE => {
                if let Some(a) = self.st.borrow_mut().marks.as_mut() {
                    a.rotate();
                }
            }
            FOLDER => {
                let s = app.settings();
                let video = self.st.borrow().video.is_some();
                shell::open_folder(&if video { s.recordings_dir() } else { s.shots_dir() });
            }
            PLAY => {
                if let Some(v) = &self.st.borrow().video {
                    if !v.player.is_playing() && v.player.time() >= v.player.duration() - 0.05 {
                        v.player.seek(v.trim.map_or(0.0, |t| t.0));
                    }
                    v.player.toggle();
                }
            }
            MUTE => {
                if let Some(v) = &self.st.borrow().video {
                    v.player.set_muted(!v.player.is_muted());
                }
            }
            TRIM => {
                if let Some(v) = &mut self.st.borrow_mut().video {
                    v.trim = if v.trim.is_some() { None } else { Some((0.0, v.player.duration())) };
                }
            }
            TRIM_OK => self.trim(),
            GIF_HIGH | GIF_LOW => self.export_gif(id == GIF_HIGH),
            i if (OPT..toolbox::FIRST).contains(&i) => self.option(i - OPT),
            i if i >= toolbox::FIRST => {
                let st = &mut *self.st.borrow_mut();
                if let Some(a) = st.marks.as_mut() {
                    st.crop = None;
                    match toolbox::command(a, i) {
                        toolbox::Effect::OpenStyle if popup != Popup::Style => st.popup = Popup::Style,
                        toolbox::Effect::OpenShapes if popup != Popup::MarkShapes => st.popup = Popup::MarkShapes,
                        toolbox::Effect::KeepOpen => st.popup = popup,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        self.changed();
    }

    /// Repaints and schedules the automatic copy after an edit.
    fn changed(&self) {
        let pending = {
            let st = self.st.borrow();
            st.marks.as_ref().is_some_and(|a| a.revision != st.copied_revision && !a.is_editing_text())
        };
        if pending && self.settings().auto_copy {
            unsafe { SetTimer(Some(self.hwnd()), TIMER_COPY, 400, None) };
        }
        self.redraw();
    }

    fn export(&self) -> Option<Image> {
        let gpu = self.app.upgrade()?.gpu().ok()?;
        let mut st = self.st.borrow_mut();
        let a = st.marks.as_mut()?;
        a.finish_text();
        a.export(&gpu).inspect_err(|e| crate::log!("export failed: {e}")).ok()
    }

    fn copy(&self, announce: bool) {
        let Some(app) = self.app.upgrade() else { return };
        if let Some(v) = &self.st.borrow().video {
            let result = shell::copy_file(app.hwnd(), &v.path);
            if let Err(e) = &result {
                crate::log!("copy failed: {e}");
            }
        } else {
            let Some(img) = self.export() else { return };
            {
                let mut st = self.st.borrow_mut();
                st.copied_revision = st.marks.as_ref().map_or(0, |a| a.revision);
            }
            let offer = clip::offer(Arc::new(img), announce);
            std::thread::spawn(move || {
                offer.compress();
                // Long enough for a quick paste. The editor can stay open for hours.
                std::thread::sleep(std::time::Duration::from_secs(5));
                clip::settle();
            });
        }
        if announce {
            self.note(tr("Copied to clipboard", "In Zwischenablage kopiert"));
        }
    }

    /// Returns false if the user cancelled.
    fn save(&self) {
        let current = self.st.borrow().path.clone();
        let video = self.st.borrow().video.as_ref().map(|v| v.path.clone());
        if let Some(src) = video {
            let name = src.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let kind = Dialog::Save {
                filters: &[("MP4", "*.mp4")],
                folder: self.settings().recordings_dir(),
                name,
                ext: "mp4",
            };
            if let Some(dst) = shell::file_dialog(self.hwnd(), kind)
                && dst != src
            {
                self.background(tr("Saving", "Speichern"), move || {
                    std::fs::copy(&src, &dst).map(|_| tr("Saved", "Gespeichert").to_string()).map_err(|e| e.to_string())
                });
            }
            return;
        }
        let Some(img) = self.export() else { return };
        let Some(path) = app::save_dialog(self.hwnd(), &self.settings(), current.as_deref()) else { return };
        match hdr::save(&img, &path, current.as_ref() == Some(&path)) {
            Ok(()) => {
                {
                    let mut st = self.st.borrow_mut();
                    st.saved_revision = st.marks.as_ref().map_or(0, |a| a.revision);
                    st.path = Some(path);
                }
                self.update_title();
                self.note(tr("Saved", "Gespeichert"));
            }
            Err(e) => {
                crate::log!("save failed: {e}");
                self.note(tr("Couldn't save the file", "Datei konnte nicht gespeichert werden"));
            }
        }
    }

    /// A file with the current picture, for other programs.
    fn working_file(&self) -> Option<PathBuf> {
        {
            let st = self.st.borrow();
            if let Some(v) = &st.video {
                return Some(v.path.clone());
            }
            let edited = st.marks.as_ref()?.revision != st.saved_revision;
            if let Some(p) = st.path.clone().filter(|p| !edited && p.exists()) {
                return Some(p);
            }
        }
        let img = self.export()?;
        let dir = settings::data_dir().join("Recent");
        let _ = std::fs::create_dir_all(&dir);
        let path = settings::unique_path(&dir, &settings::timestamp_name("Screenshot"), "png");
        img.save(&path).ok()?;
        Some(path)
    }

    fn share(&self) {
        let Some(path) = self.working_file() else { return };
        let title = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if let Err(e) = shell::share(self.hwnd(), &path, &title) {
            crate::log!("share failed: {e}");
            self.note(tr("Sharing isn't available", "Teilen ist nicht verfügbar"));
        }
    }

    /// Moves the files of the picture to the Recycle Bin and closes the window. The clipboard
    /// keeps the picture.
    fn delete(&self) {
        // A file that is written later would stay behind.
        app::finish_saves();
        let files = match &self.st.borrow().path {
            Some(p) => hdr::files_of(p),
            None => Vec::new(),
        };
        // Can show a message, so nothing may be borrowed.
        match shell::recycle(self.hwnd(), &files) {
            Ok(true) => {
                self.hide();
                // There is nothing left to ask about.
                self.st.borrow_mut().reset();
                let _ = unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            Ok(false) => {}
            Err(e) => {
                crate::log!("delete failed: {e}");
                self.note(tr("Couldn't delete the file", "Datei konnte nicht gelöscht werden"));
            }
        }
    }

    /// Asks about unsaved edits if the user wants that. Returns false to stay.
    fn confirm_discard(&self) -> bool {
        let edited = {
            let st = self.st.borrow();
            st.marks.as_ref().is_some_and(|a| a.revision != st.saved_revision)
        };
        if !edited || !self.settings().ask_to_save {
            return true;
        }
        let text = tr("Save changes to this screenshot?", "Änderungen an diesem Screenshot speichern?");
        let answer = unsafe {
            MessageBoxW(
                Some(self.hwnd()),
                &HSTRING::from(text),
                w!("Mellowcap"),
                MB_YESNOCANCEL | MB_ICONQUESTION,
            )
        };
        match answer {
            IDYES => {
                self.save();
                let st = self.st.borrow();
                st.marks.as_ref().is_none_or(|a| a.revision == st.saved_revision)
            }
            IDNO => true,
            _ => false,
        }
    }

    /// Runs a long file operation and reports its message in the window.
    fn background(&self, label: &str, job: impl FnOnce() -> std::result::Result<String, String> + Send + 'static) {
        self.st.borrow_mut().busy = Some(label.into());
        self.redraw();
        let hwnd = self.hwnd().0 as isize;
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            let result = job();
            app::run_on_ui(move || {
                let Some(e) = app::app().and_then(|a| a.editor(HWND(hwnd as _))) else { return };
                e.st.borrow_mut().busy = None;
                match result {
                    Ok(text) => e.note(&text),
                    Err(err) => {
                        crate::log!("background job failed: {err}");
                        e.note(tr("That didn't work", "Das hat nicht funktioniert"));
                    }
                }
            });
        });
    }

    fn trim(&self) {
        let (src, from, to) = {
            let mut st = self.st.borrow_mut();
            let Some(v) = st.video.as_mut() else { return };
            let Some((from, to)) = v.trim.take() else { return };
            v.player.pause();
            (v.path.clone(), from, to)
        };
        let stem = format!("{} {}", src.file_stem().unwrap_or_default().to_string_lossy(), tr("trimmed", "gekürzt"));
        let dst = settings::unique_path(src.parent().unwrap_or(Path::new(".")), &stem, "mp4");
        self.background(tr("Trimming", "Wird gekürzt"), move || {
            player::trim(&src, &dst, from, to).map_err(|e| e.to_string())?;
            app::run_on_ui(move || {
                if let Some(a) = app::app() {
                    a.open_file(&dst);
                }
            });
            Ok(tr("Saved as a new video", "Als neues Video gespeichert").into())
        });
    }

    fn export_gif(&self, high: bool) {
        let Some(src) = self.st.borrow().video.as_ref().map(|v| v.path.clone()) else { return };
        let kind = Dialog::Save {
            filters: &[("GIF", "*.gif")],
            folder: self.settings().recordings_dir(),
            name: src.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            ext: "gif",
        };
        if let Some(dst) = shell::file_dialog(self.hwnd(), kind) {
            self.background(tr("Exporting GIF", "GIF wird exportiert"), move || {
                player::export_gif(&src, &dst, high).map_err(|e| e.to_string())?;
                Ok(tr("GIF saved", "GIF gespeichert").into())
            });
        }
    }

    // --- input -----------------------------------------------------------------------------

    fn mouse_down(&self, x: f32, y: f32, double: bool) {
        let s = self.scale.get();
        let hit = {
            let st = &mut *self.st.borrow_mut();
            st.mouse = (x, y);
            st.ui.mouse_down(x / s, y / s)
        };
        unsafe { SetCapture(self.hwnd()) };
        if hit {
            self.press(x / s);
            return self.redraw();
        }
        let st = &mut *self.st.borrow_mut();
        if st.popup != Popup::None {
            st.popup = Popup::None;
            st.ui.mouse_leave();
            return self.redraw();
        }
        if st.settings_page {
            return;
        }
        let Some(m) = self.image_view(st) else { return };
        let p = to_image(&m, (x, y));
        let slack = 6.0 * s / m.M11;
        if let Some(c) = st.crop {
            let edges = crop_edges(c, p, slack * 1.6);
            st.drag = if edges.iter().any(|e| *e) || c.contains(p.0, p.1) { Drag::Crop(edges, p) } else { Drag::None };
        } else if let Some(a) = st.marks.as_mut() {
            if win::key_down(VK_SPACE) && !a.is_editing_text() {
                st.drag = Drag::Pan(x, y);
            } else if !(double && a.tool == Tool::Select && a.double_click(p, slack)) {
                a.mouse_down(p, slack);
                st.drag = if a.tool == Tool::Select && a.selected.is_none() { Drag::Pan(x, y) } else { Drag::Mark };
            }
        }
        self.redraw();
    }

    /// Starts a drag on a slider-like widget.
    fn press(&self, x: f32) {
        {
            let st = &mut *self.st.borrow_mut();
            if st.ui.pressed == Some(SEEK)
                && let Some(track) = st.ui.rect_of(SEEK)
                && let Some(v) = st.video.as_mut()
            {
                let near = |t: f64| (time_x(track, v.player.duration(), t) - x).abs() < 9.0;
                st.drag = match v.trim {
                    Some((a, _)) if near(a) => Drag::TrimStart,
                    Some((_, b)) if near(b) => Drag::TrimEnd,
                    _ => Drag::Seek,
                };
                v.resume = v.player.is_playing();
                v.player.pause();
            }
        }
        self.slide(x);
    }

    fn slide(&self, x: f32) -> bool {
        let st = &mut *self.st.borrow_mut();
        if st.ui.pressed == Some(toolbox::SLIDER)
            && let (Some(track), Some(a)) = (st.ui.rect_of(toolbox::SLIDER), st.marks.as_mut())
        {
            toolbox::slide(a, track, x);
            return true;
        }
        if !matches!(st.drag, Drag::Seek | Drag::TrimStart | Drag::TrimEnd) {
            return false;
        }
        let (Some(track), Some(v)) = (st.ui.rect_of(SEEK), st.video.as_mut()) else { return false };
        let d = v.player.duration();
        let t = ((x - track.x - 10.0) / (track.w - 20.0)).clamp(0.0, 1.0) as f64 * d;
        match (st.drag, v.trim.as_mut()) {
            (Drag::TrimStart, Some(r)) => r.0 = t.min(r.1 - 0.1).max(0.0),
            (Drag::TrimEnd, Some(r)) => r.1 = t.max(r.0 + 0.1).min(d),
            _ => {}
        }
        v.player.seek(t);
        true
    }

    fn mouse_move(&self, x: f32, y: f32) {
        let s = self.scale.get();
        if self.slide(x / s) {
            return self.redraw();
        }
        let st = &mut *self.st.borrow_mut();
        st.mouse = (x, y);
        let mut dirty = false;
        if st.drag == Drag::None {
            dirty = st.ui.mouse_move(x / s, y / s);
            if dirty {
                unsafe { SetTimer(Some(self.hwnd()), TIMER_TIP, 600, None) };
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd(),
                ..Default::default()
            };
            let _ = unsafe { TrackMouseEvent(&mut track) };
        } else if let Drag::Pan(px, py) = st.drag {
            st.pan.0 += x - px;
            st.pan.1 += y - py;
            st.drag = Drag::Pan(x, y);
            dirty = true;
        } else if let Some(m) = self.image_view(st) {
            let p = to_image(&m, (x, y));
            let a = st.marks.as_mut().unwrap();
            if st.drag == Drag::Mark {
                a.mouse_move(p, win::key_down(VK_SHIFT), 6.0 * s / m.M11);
            } else if let (Drag::Crop(e, from), Some(c)) = (st.drag, st.crop.as_mut()) {
                let (w, h) = (a.base().width as f32, a.base().height as f32);
                const MIN: f32 = 4.0;
                let (mut l, mut t, mut r, mut b) = (c.x, c.y, c.right(), c.bottom());
                if e == [false; 4] {
                    let dx = (p.0 - from.0).clamp(-l, w - r);
                    let dy = (p.1 - from.1).clamp(-t, h - b);
                    (l, t, r, b) = (l + dx, t + dy, r + dx, b + dy);
                    st.drag = Drag::Crop(e, (from.0 + dx, from.1 + dy));
                } else {
                    if e[0] {
                        l = p.0.clamp(0.0, r - MIN);
                    }
                    if e[1] {
                        t = p.1.clamp(0.0, b - MIN);
                    }
                    if e[2] {
                        r = p.0.clamp(l + MIN, w);
                    }
                    if e[3] {
                        b = p.1.clamp(t + MIN, h);
                    }
                }
                *c = rect(l, t, r - l, b - t);
            }
            dirty = true;
        }
        if dirty {
            self.redraw();
        }
    }

    fn mouse_up(&self, x: f32, y: f32) {
        let _ = unsafe { ReleaseCapture() };
        let s = self.scale.get();
        let clicked = {
            let st = &mut *self.st.borrow_mut();
            match std::mem::replace(&mut st.drag, Drag::None) {
                Drag::Mark => st.marks.iter_mut().for_each(|a| a.mouse_up()),
                Drag::Seek | Drag::TrimStart | Drag::TrimEnd => {
                    if let Some(v) = st.video.as_mut()
                        && std::mem::take(&mut v.resume)
                    {
                        v.player.toggle();
                    }
                }
                Drag::Pan(..) => {
                    if let Some(a) = st.marks.as_mut() {
                        a.mouse_up();
                    }
                }
                _ => {}
            }
            st.ui.mouse_up(x / s, y / s)
        };
        match clicked {
            Some(id) => self.command(id),
            None => self.changed(),
        }
    }

    fn wheel(&self, delta: f32, horizontal: bool, screen: (i32, i32)) {
        let mut p = POINT { x: screen.0, y: screen.1 };
        let _ = unsafe { ScreenToClient(self.hwnd(), &mut p) };
        let ctrl = win::key_down(VK_CONTROL);
        if self.st.borrow().settings_page {
            let mut st = self.st.borrow_mut();
            st.scroll = (st.scroll - delta * 60.0).clamp(0.0, st.scroll_max);
        } else if ctrl {
            let z = self.image_view(&self.st.borrow()).map(|m| m.M11);
            if let Some(z) = z {
                self.zoom_to(z * 1.2f32.powf(delta), (p.x as f32, p.y as f32));
            }
        } else {
            let mut st = self.st.borrow_mut();
            if st.zoom.is_some() {
                let d = delta * 80.0 * self.scale.get();
                if horizontal || win::key_down(VK_SHIFT) { st.pan.0 += d } else { st.pan.1 += d }
            }
        }
        self.redraw();
    }

    fn key(&self, vk: VIRTUAL_KEY) -> bool {
        let ctrl = win::key_down(VK_CONTROL);
        let shift = win::key_down(VK_SHIFT);
        let typing = {
            let st = &mut *self.st.borrow_mut();
            let text = st.marks.as_mut().filter(|a| a.is_editing_text());
            let typing = text.is_some();
            if let Some(a) = text {
                if vk == VK_ESCAPE {
                    a.finish_text();
                } else if ctrl && vk == VK_V {
                    if let Some(t) = shell::clipboard_text(self.hwnd()) {
                        a.type_text(&t.replace("\r\n", "\n"));
                    }
                } else if !a.text_key(vk.0) && !ctrl {
                    return false;
                }
            }
            typing
        };
        if typing {
            self.changed();
            return true;
        }
        let (image, video, crop) = {
            let st = self.st.borrow();
            (st.marks.is_some(), st.video.is_some(), st.crop.is_some())
        };
        match vk {
            VK_N if ctrl => self.command(NEW),
            VK_O if ctrl => self.command(OPEN),
            VK_S if ctrl && (image || video) => self.command(SAVE),
            VK_C if ctrl && (image || video) => self.command(COPY),
            VK_P if ctrl && image => self.command(PRINT),
            VK_E if ctrl && video => self.command(TRIM),
            VK_U if ctrl && image => {
                if let Some(a) = self.st.borrow_mut().marks.as_mut() {
                    a.set_tool(Tool::Blur);
                }
                self.changed();
            }
            VK_Z | VK_Y if ctrl => {
                if let Some(a) = self.st.borrow_mut().marks.as_mut() {
                    if vk == VK_Z && !shift { a.undo() } else { a.redo() }
                }
                self.changed();
            }
            VK_0 | VK_NUMPAD0 if ctrl => self.command(ZOOM_FIT),
            VK_1 | VK_NUMPAD1 if ctrl => {
                let c = self.canvas(false).center();
                self.zoom_to(1.0, c);
                self.redraw();
            }
            VK_OEM_PLUS | VK_ADD | VK_OEM_MINUS | VK_SUBTRACT if ctrl => {
                let z = self.image_view(&self.st.borrow()).map(|m| m.M11);
                if let Some(z) = z {
                    let f = if matches!(vk, VK_OEM_PLUS | VK_ADD) { 1.25 } else { 0.8 };
                    self.zoom_to(z * f, self.canvas(false).center());
                    self.redraw();
                }
            }
            // Not behind the settings, where nobody sees which picture it is.
            VK_DELETE if ctrl && image && !self.st.borrow().settings_page => self.command(DELETE),
            VK_DELETE if image => {
                if let Some(a) = self.st.borrow_mut().marks.as_mut() {
                    a.delete_selected();
                }
                self.changed();
            }
            VK_ESCAPE => {
                let st = &mut *self.st.borrow_mut();
                if st.popup != Popup::None {
                    st.popup = Popup::None;
                } else if st.crop.take().is_some() {
                } else if st.settings_page {
                    st.settings_page = false;
                } else if let Some(a) = st.marks.as_mut() {
                    a.set_tool(Tool::Select);
                }
                self.redraw();
            }
            VK_TAB => {
                self.st.borrow_mut().ui.tab(shift);
                self.redraw();
            }
            VK_RETURN | VK_SPACE => {
                let focus = self.st.borrow().ui.focus;
                match focus {
                    Some(id) => self.command(id),
                    None if crop && vk == VK_RETURN => self.command(CROP_OK),
                    None if video => self.command(PLAY),
                    None => return false,
                }
            }
            VK_LEFT | VK_RIGHT if video => {
                if let Some(v) = &self.st.borrow().video {
                    v.player.seek(v.player.time() + if vk == VK_LEFT { -5.0 } else { 5.0 });
                }
                self.redraw();
            }
            VK_M if video => self.command(MUTE),
            _ => return false,
        }
        true
    }

    fn cursor(&self) {
        let st = self.st.borrow();
        let s = self.scale.get();
        let mut id = IDC_ARROW;
        if st.popup == Popup::None && !st.settings_page && st.ui.hit(st.mouse.0 / s, st.mouse.1 / s).is_none() {
            if let (Some(m), Some(a)) = (self.image_view(&st), &st.marks) {
                let p = to_image(&m, st.mouse);
                if let Some(c) = st.crop {
                    id = match crop_edges(c, p, 9.6 * s / m.M11) {
                        [true, true, ..] | [_, _, true, true] => IDC_SIZENWSE,
                        [true, _, _, true] | [_, true, true, _] => IDC_SIZENESW,
                        [true, ..] | [_, _, true, _] => IDC_SIZEWE,
                        [_, true, ..] | [.., true] => IDC_SIZENS,
                        _ if c.contains(p.0, p.1) => IDC_SIZEALL,
                        _ => IDC_ARROW,
                    };
                } else {
                    id = match a.tool {
                        Tool::Select => IDC_ARROW,
                        Tool::Text => IDC_IBEAM,
                        _ => IDC_CROSS,
                    };
                }
            }
        }
        set_cursor(id);
    }

    // --- painting --------------------------------------------------------------------------

    fn paint(&self) {
        let result = {
            let surface = self.surface.borrow();
            let Some(surface) = surface.as_ref() else { return };
            let (w, h) = win::client_size(self.hwnd());
            surface.resize(w, h).and_then(|_| {
                surface.pace();
                surface.paint(self.scale.get(), |c| {
                    let st = &mut *self.st.borrow_mut();
                    st.ui.begin();
                    if st.settings_page { self.paint_settings(c, st) } else { self.paint_main(c, st, surface) }
                })
            })
        };
        if let Err(e) = result {
            crate::log!("editor paint failed: {e}");
            if let Some(gpu) = self.app.upgrade().and_then(|a| a.gpu().ok()) {
                let _ = self.create_surface(&gpu);
                self.redraw();
            }
        }
    }

    fn paint_main(&self, c: &Canvas, st: &mut State, surface: &Surface) {
        let t = self.theme.get();
        let area = self.canvas(st.video.is_some());
        c.pixels(0.0, 0.0);
        c.clip(area, || {
            if st.video.is_some() {
                self.paint_video(c, st, surface);
            } else {
                self.paint_image(c, st);
            }
        });
        c.dip();
        let client = self.client();
        if st.marks.is_none() && st.video.is_none() {
            let r = rect(0.0, BAR, client.w, client.h - BAR);
            let text = if st.mode == Mode::Record {
                tr("Press Windows logo key + Shift + R to start a recording.", "Windows-Logo-Taste + Umschalt + R startet eine Aufzeichnung.")
            } else {
                tr("Press Windows logo key + Shift + S to start a snip.", "Windows-Logo-Taste + Umschalt + S startet einen Screenshot.")
            };
            c.text(text, r, BODY, t.text2, Align::Center);
        }
        if st.video.is_some() {
            self.paint_timeline(c, st, rect(0.0, client.h - TIMELINE, client.w, TIMELINE));
        }
        self.paint_bar(c, st, client);
        if let Some(text) = st.busy.as_ref().or(st.note.as_ref()) {
            let w = c.measure(text, BODY, 500.0).0 + 40.0;
            let bottom = if st.video.is_some() { TIMELINE } else { 0.0 };
            let r = rect((client.w - w) / 2.0, client.h - bottom - 64.0, w, 40.0);
            c.panel(r, 8.0, &t);
            c.text(text, r, BODY, t.text, Align::Center);
        }
        st.ui.tooltip(c, &t, client);
    }

    fn paint_image(&self, c: &Canvas, st: &mut State) {
        self.clamp_pan(st);
        let Some(m) = self.image_view(st) else { return };
        let Some(a) = st.marks.as_ref() else { return };
        let base = a.base().clone();
        let key = Rc::as_ptr(&base);
        if st.base_bitmap.as_ref().is_none_or(|b| b.0 != key) {
            st.base_bitmap = upload(c.dc, &base).ok().map(|b| (key, b));
        }
        let Some((_, bmp)) = &st.base_bitmap else { return };
        let (w, h) = (base.width as f32, base.height as f32);
        let z = m.M11;
        let mode = if z >= 2.0 {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else if z == 1.0 {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        };
        unsafe {
            c.transform(&m);
            c.dc.DrawBitmap(bmp, None, 1.0, mode, None, None);
        }
        // Marks may reach over the edge but only the picture is exported.
        c.clip(rect(0.0, 0.0, w, h), || a.draw(c, m, true));
        if let Some(r) = st.crop {
            c.transform(&m);
            let dim = rgb(0).alpha(0.55);
            c.fill(rect(0.0, 0.0, w, r.y), dim);
            c.fill(rect(0.0, r.bottom(), w, h - r.bottom()), dim);
            c.fill(rect(0.0, r.y, r.x, r.h), dim);
            c.fill(rect(r.right(), r.y, w - r.right(), r.h), dim);
            let px = self.scale.get() / z;
            c.stroke(r, rgb(0xffffff), 1.0 * px);
            let l = (18.0 * px).min(r.w / 2.0).min(r.h / 2.0);
            for (x, dx) in [(r.x, 1.0), (r.right(), -1.0)] {
                for (y, dy) in [(r.y, 1.0), (r.bottom(), -1.0)] {
                    c.line((x, y), (x + dx * l, y), rgb(0xffffff), 4.0 * px);
                    c.line((x, y), (x, y + dy * l), rgb(0xffffff), 4.0 * px);
                }
            }
        }
    }

    fn paint_video(&self, c: &Canvas, st: &mut State, surface: &Surface) {
        let Some(v) = &st.video else { return };
        if let Err(e) = v.player.update(&surface.dc, &surface.gpu.d3d) {
            crate::log!("video frame failed: {e}");
        }
        let Some(bmp) = v.player.bitmap() else { return };
        let (w, h) = v.player.size.get();
        let m = self.view(st, w as f32, h as f32);
        unsafe {
            c.transform(&m);
            c.dc.DrawBitmap(&bmp, None, 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
        }
    }

    fn paint_timeline(&self, c: &Canvas, st: &mut State, r: Rect) {
        let t = self.theme.get();
        let Some(v) = &st.video else { return };
        let (now, total) = (v.player.time(), v.player.duration());
        let ui = &mut st.ui;
        let y = r.y + 12.0;
        let (glyph, tip) = if v.player.is_playing() {
            (icon::PAUSE, tr("Pause", "Anhalten"))
        } else {
            (icon::PLAY, tr("Play", "Wiedergeben"))
        };
        ui.icon_button(c, &t, PLAY, rect(16.0, y, 40.0, 40.0), glyph, Look::Subtle, tip);
        c.text(&player::format_time(now), rect(60.0, y, 60.0, 40.0), BODY, t.text, Align::Center);
        c.text(&player::format_time(total), rect(r.w - 124.0, y, 60.0, 40.0), BODY, t.text2, Align::Center);
        let (glyph, tip) = if v.player.is_muted() {
            (icon::MUTE, tr("Unmute (M)", "Stummschaltung aufheben (M)"))
        } else {
            (icon::VOLUME, tr("Mute (M)", "Stumm schalten (M)"))
        };
        ui.icon_button(c, &t, MUTE, rect(r.w - 56.0, y, 40.0, 40.0), glyph, Look::Subtle, tip);
        let track = rect(124.0, y, (r.w - 252.0).max(40.0), 40.0);
        ui.control(c, &t, SEEK, track, Look::Subtle, "");
        let cy = track.y + 20.0;
        let (x0, x1) = (time_x(track, total, 0.0), time_x(track, total, total));
        let x = time_x(track, total, now);
        c.fill_round(rect(x0, cy - 2.0, x1 - x0, 4.0), 2.0, t.text2.alpha(0.5));
        if let Some((a, b)) = v.trim {
            let (a, b) = (time_x(track, total, a), time_x(track, total, b));
            c.fill_round(rect(a, cy - 12.0, b - a, 24.0), 4.0, t.accent.alpha(0.3));
            c.fill_round(rect(a - 3.0, cy - 14.0, 6.0, 28.0), 3.0, t.accent);
            c.fill_round(rect(b - 3.0, cy - 14.0, 6.0, 28.0), 3.0, t.accent);
        } else {
            c.fill_round(rect(x0, cy - 2.0, x - x0, 4.0), 2.0, t.accent);
        }
        c.ellipse(x, cy, 7.0, 7.0, t.text);
    }

    fn paint_bar(&self, c: &Canvas, st: &mut State, client: Rect) {
        let t = &self.theme.get();
        const B: f32 = 40.0;
        let y = 4.0;
        let ui = &mut st.ui;
        ui.block(rect(0.0, 0.0, client.w, BAR));
        let look = |on: bool| if on { Look::Checked } else { Look::Subtle };

        let new = tr("New", "Neu");
        let w = c.measure(new, BODY, 200.0).0 + 52.0;
        let r = rect(8.0, y + 4.0, w, 32.0);
        let record = st.mode == Mode::Record;
        let tip = if record { tr("New recording (Ctrl + N)", "Neue Aufzeichnung (Strg + N)") } else { tr("New screenshot (Ctrl + N)", "Neuer Screenshot (Strg + N)") };
        let fg = ui.control(c, t, NEW, r, Look::Accent, tip);
        c.icon(icon::ADD, rect(r.x + 8.0, r.y, 24.0, r.h), 14.0, fg);
        c.text(new, rect(r.x + 36.0, r.y, w - 40.0, r.h), BODY, fg, Align::Left);
        let mut x = r.right() + 10.0;
        ui.icon_button(c, t, MODE_SNIP, rect(x, y, B, B), icon::CAMERA, look(!record), tr("Snip", "Ausschneiden"));
        x += B + 2.0;
        ui.icon_button(c, t, MODE_RECORD, rect(x, y, B, B), icon::VIDEO, look(record), tr("Record", "Aufzeichnen"));
        x += B + 6.0;
        ui.drop_button(c, t, SHAPE, rect(x, y, 56.0, B), st.shape.icon(), Look::Subtle, tr("Snipping area", "Ausschneidebereich"));
        x += 58.0;
        ui.drop_button(c, t, DELAY, rect(x, y, 56.0, B), icon::TIMER, Look::Subtle, tr("Delay snip", "Verzögern"));
        if st.delay > 0 {
            c.text(&st.delay.to_string(), rect(x + 26.0, y + 4.0, 14.0, 14.0), Font { size: 10.0, bold: true }, t.accent, Align::Center);
        }
        x += 60.0;

        // Right side, from the edge inwards.
        let mut rx = client.w - 8.0;
        let mut right = |ui: &mut Ui, id, glyph, look, tip| {
            rx -= B;
            ui.icon_button(c, t, id, rect(rx, y, B, B), glyph, look, tip);
            rx -= 2.0;
        };
        right(ui, MORE, icon::MORE, Look::Subtle, tr("See more", "Mehr anzeigen"));
        if st.marks.is_some() || st.video.is_some() {
            right(ui, SHARE, icon::SHARE, Look::Subtle, tr("Share", "Teilen"));
            right(ui, COPY, icon::COPY, Look::Subtle, tr("Copy (Ctrl + C)", "Kopieren (Strg + C)"));
            right(ui, SAVE, icon::SAVE, Look::Subtle, tr("Save as (Ctrl + S)", "Speichern unter (Strg + S)"));
        }
        if st.marks.is_some() {
            right(ui, OCR, icon::OCR, Look::Subtle, tr("Copy all text", "Gesamten Text kopieren"));
            right(ui, DELETE, icon::DELETE, Look::Subtle, tr("Delete (Ctrl + Del)", "Löschen (Strg + Entf)"));
            if st.zoom.is_some() {
                right(ui, ZOOM_FIT, icon::ZOOM, Look::Subtle, tr("Fit to window (Ctrl + 0)", "An Fenster anpassen (Strg + 0)"));
            }
        }
        if let Some(v) = &st.video {
            right(ui, TRIM, icon::TRIM, look(v.trim.is_some()), tr("Video trim (Ctrl + E)", "Video kürzen (Strg + E)"));
        }

        let confirm = if st.crop.is_some() {
            Some((CROP_OK, CROP_CANCEL))
        } else if st.video.as_ref().is_some_and(|v| v.trim.is_some()) {
            Some((TRIM_OK, TRIM))
        } else {
            None
        };
        if let Some((ok, cancel)) = confirm {
            let left = (x + rx) / 2.0 - 104.0;
            ui.text_button(c, t, ok, rect(left, y + 4.0, 100.0, 32.0), tr("Apply", "Anwenden"), Look::Accent);
            ui.text_button(c, t, cancel, rect(left + 108.0, y + 4.0, 100.0, 32.0), tr("Cancel", "Abbrechen"), Look::Standard);
        } else if let Some(a) = st.marks.as_mut() {
            let w = toolbox::width(true);
            let left = ((client.w - w) / 2.0).clamp(x, (rx - w).max(x));
            toolbox::paint(ui, c, t, a, left, y, true);
        }

        match st.popup {
            Popup::Shape => {
                let anchor = ui.rect_of(SHAPE).unwrap_or_default();
                let mut shapes = vec![(0, Shape::Rect), (1, Shape::Window), (2, Shape::Full)];
                if !record {
                    shapes.push((3, Shape::Free));
                }
                let items: Vec<_> = shapes
                    .into_iter()
                    .map(|(i, s)| menu_item(SHAPE_ITEM + i, s.icon(), s.label()).checked(s == st.shape))
                    .collect();
                menu(ui, c, t, anchor, client, &items);
            }
            Popup::Delay => {
                let anchor = ui.rect_of(DELAY).unwrap_or_default();
                let labels = [
                    tr("No delay", "Keine Verzögerung"),
                    tr("3 seconds", "3 Sekunden"),
                    tr("5 seconds", "5 Sekunden"),
                    tr("10 seconds", "10 Sekunden"),
                ];
                let items: Vec<_> = (0..4)
                    .map(|i| menu_item(DELAY_ITEM + i, icon::TIMER, labels[i as usize]).checked(DELAYS[i as usize] == st.delay))
                    .collect();
                menu(ui, c, t, anchor, client, &items);
            }
            Popup::More => {
                let anchor = ui.rect_of(MORE).unwrap_or_default();
                let mut items = vec![menu_item(OPEN, icon::OPEN, tr("Open file", "Datei öffnen")).hint(tr("Ctrl+O", "Strg+O"))];
                if st.marks.is_some() {
                    items.push(menu_item(PAINT, icon::PAINT, tr("Edit in Paint", "In Paint bearbeiten")));
                    items.push(menu_item(PRINT, icon::PRINT, tr("Print", "Drucken")).hint(tr("Ctrl+P", "Strg+P")));
                    items.push(menu_item(ROTATE, icon::ROTATE, tr("Rotate right 90\u{b0}", "Um 90\u{b0} nach rechts drehen")));
                }
                if st.video.is_some() {
                    items.push(menu_item(GIF_HIGH, icon::VIDEO, tr("Create GIF, high quality", "GIF erstellen, hohe Qualität")));
                    items.push(menu_item(GIF_LOW, icon::VIDEO, tr("Create GIF, small file", "GIF erstellen, kleine Datei")));
                    items.push(menu_item(FOLDER, icon::FOLDER, tr("Open recordings folder", "Aufzeichnungsordner öffnen")));
                } else {
                    items.push(menu_item(FOLDER, icon::FOLDER, tr("Open screenshots folder", "Screenshotordner öffnen")));
                }
                items.push(menu_item(SETTINGS, icon::SETTINGS, tr("Settings", "Einstellungen")));
                menu(ui, c, t, anchor, client, &items);
            }
            Popup::Style => {
                if let Some(a) = st.marks.as_mut() {
                    toolbox::paint_style(ui, c, t, a, client);
                }
            }
            Popup::MarkShapes => {
                if let Some(a) = st.marks.as_mut() {
                    toolbox::paint_shapes(ui, c, t, a, client);
                }
            }
            Popup::None => {}
        }
    }
}

impl State {
    fn reset(&mut self) {
        self.marks = None;
        self.video = None;
        self.path = None;
        self.settings_page = false;
        self.zoom = None;
        self.pan = (0.0, 0.0);
        self.crop = None;
        self.drag = Drag::None;
        self.note = None;
        self.copied_revision = 0;
        self.saved_revision = 0;
        self.base_bitmap = None;
    }
}

fn to_image(m: &Matrix3x2, p: (f32, f32)) -> Pt {
    ((p.0 - m.M31) / m.M11, (p.1 - m.M32) / m.M22)
}

fn time_x(track: Rect, total: f64, t: f64) -> f32 {
    track.x + 10.0 + (track.w - 20.0) * if total > 0.0 { (t / total).clamp(0.0, 1.0) as f32 } else { 0.0 }
}

/// Which edges (left, top, right, bottom) of the crop frame are near `p`.
fn crop_edges(c: Rect, p: Pt, d: f32) -> [bool; 4] {
    if !c.inset(-d).contains(p.0, p.1) {
        return [false; 4];
    }
    let near = |a: f32, b: f32| (a - b).abs() <= d;
    let (l, t) = (near(p.0, c.x), near(p.1, c.y));
    [l, t, !l && near(p.0, c.right()), !t && near(p.1, c.bottom())]
}

/// Work area and scale of the window's monitor, or of the one with the mouse.
fn work_area(hwnd: Option<HWND>) -> (RECT, f32) {
    unsafe {
        let m = match hwnd {
            Some(h) => MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromPoint(win::cursor_pos(), MONITOR_DEFAULTTONEAREST),
        };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(m, &mut info);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (info.rcWork, dx as f32 / 96.0)
    }
}

// --- settings page -------------------------------------------------------------------------

enum Row {
    Heading(&'static str),
    Toggle(&'static str, &'static str, fn(&mut Settings) -> &mut bool),
    /// Cycles through labelled values.
    Choice(&'static str, &'static [(&'static str, &'static str)], fn(&mut Settings) -> &mut u32),
    ShotsFolder,
    RecordingsFolder,
}

fn rows() -> Vec<Row> {
    use Row::*;
    vec![
        Heading(tr("Shortcuts", "Tastenkombinationen")),
        Toggle(
            tr("Use Windows shortcuts", "Windows-Tastenkombinationen verwenden"),
            tr("Win + Shift + S, R and T open Mellowcap instead of Snipping Tool", "Win + Umschalt + S, R und T öffnen Mellowcap statt Snipping Tool"),
            |s| &mut s.take_over_shortcuts,
        ),
        Toggle(
            tr("Use the Print screen key", "Drucktaste verwenden"),
            tr("Follows the switch under Accessibility > Keyboard in Windows settings", "Folgt dem Schalter unter Barrierefreiheit > Tastatur in den Windows-Einstellungen"),
            |s| &mut s.print_key,
        ),
        Heading(tr("Snipping", "Ausschneiden")),
        Toggle(
            tr("Automatically save screenshots", "Screenshots automatisch speichern"),
            tr("Screenshots are saved to your screenshots folder", "Screenshots werden im Screenshotordner gespeichert"),
            |s| &mut s.auto_save_shots,
        ),
        ShotsFolder,
        Toggle(
            tr("Also save screenshots in HDR", "Screenshots zusätzlich in HDR speichern"),
            tr("Adds a second PNG file that keeps the brightness of HDR content", "Legt eine zweite PNG-Datei an, die die Helligkeit von HDR-Inhalten behält"),
            |s| &mut s.hdr_shots,
        ),
        Toggle(
            tr("Automatically copy changes", "Änderungen automatisch kopieren"),
            tr("Copies the screenshot again after every edit", "Kopiert den Screenshot nach jeder Bearbeitung erneut"),
            |s| &mut s.auto_copy,
        ),
        Toggle(tr("Ask to save edited screenshots", "Speichern bearbeiteter Screenshots anbieten"), "", |s| &mut s.ask_to_save),
        Toggle(tr("Multiple windows", "Mehrere Fenster"), tr("Open new screenshots in different windows", "Neue Screenshots in eigenen Fenstern öffnen"), |s| &mut s.multiple_windows),
        Toggle(tr("Add border to each screenshot", "Jedem Screenshot einen Rahmen hinzufügen"), "", |s| &mut s.border),
        Choice(tr("Color format", "Farbformat"), &[("HEX", "HEX"), ("RGB", "RGB"), ("HSL", "HSL")], |s| &mut s.color_format),
        Toggle(tr("Remove line breaks from copied text", "Zeilenumbrüche aus kopiertem Text entfernen"), "", |s| &mut s.remove_line_breaks),
        Heading(tr("Screen recording", "Bildschirmaufzeichnung")),
        Toggle(tr("Automatically save screen recordings", "Bildschirmaufzeichnungen automatisch speichern"), "", |s| &mut s.auto_save_recordings),
        RecordingsFolder,
        Toggle(
            tr("Record HDR monitors in HDR", "HDR-Monitore in HDR aufzeichnen"),
            tr("Keeps the brightness, but not every player can show such videos", "Behält die Helligkeit, aber nicht jeder Player kann solche Videos zeigen"),
            |s| &mut s.hdr_recordings,
        ),
        Toggle(tr("Include microphone input by default", "Mikrofon standardmäßig aufnehmen"), "", |s| &mut s.record_mic),
        Toggle(tr("Include system audio by default", "Systemaudio standardmäßig aufnehmen"), "", |s| &mut s.record_audio),
        Heading(tr("Appearance", "Darstellung")),
        Choice(
            tr("App theme", "App-Design"),
            &[("Use system setting", "Systemeinstellung"), ("Light", "Hell"), ("Dark", "Dunkel")],
            |s| &mut s.theme,
        ),
    ]
}

impl Editor {
    fn paint_settings(&self, c: &Canvas, st: &mut State) {
        let t = &self.theme.get();
        let client = self.client();
        c.dip();
        let mut s = self.settings();
        let w = (client.w - 48.0).min(760.0);
        let x = (client.w - w) / 2.0;
        let mut y = BAR + 8.0 - st.scroll;
        c.clip(rect(0.0, BAR, client.w, client.h - BAR), || {
            for (i, row) in rows().iter().enumerate() {
                let id = OPT + i as u32;
                if let Row::Heading(text) = row {
                    c.text(text, rect(x, y + 10.0, w, 28.0), STRONG, t.text, Align::Left);
                    y += 42.0;
                    continue;
                }
                let r = rect(x, y, w, 60.0);
                c.fill_round(r, 6.0, t.control);
                c.stroke_round(rect(r.x + 0.5, r.y + 0.5, r.w - 1.0, r.h - 1.0), 6.0, t.border.alpha(0.5), 1.0);
                let folder;
                let (label, detail): (&str, &str) = match row {
                    Row::Toggle(l, d, _) => (l, d),
                    Row::Choice(l, ..) => (l, ""),
                    Row::ShotsFolder => {
                        folder = s.shots_dir().display().to_string();
                        (tr("Screenshots folder", "Screenshotordner"), &folder)
                    }
                    Row::RecordingsFolder => {
                        folder = s.recordings_dir().display().to_string();
                        (tr("Recordings folder", "Aufzeichnungsordner"), &folder)
                    }
                    Row::Heading(_) => unreachable!(),
                };
                let tw = w - 230.0;
                if detail.is_empty() {
                    c.text(label, rect(x + 16.0, y, tw, 60.0), BODY, t.text, Align::Left);
                } else {
                    c.text(label, rect(x + 16.0, y + 9.0, tw, 22.0), BODY, t.text, Align::Left);
                    c.clip(rect(x + 16.0, y + 30.0, w - 80.0, 22.0), || {
                        c.text(detail, rect(x + 16.0, y + 30.0, w.max(900.0), 20.0), CAPTION, t.text2, Align::Left)
                    });
                }
                // Rows scrolled under the bar must not catch clicks meant for it.
                if y > BAR - 40.0 {
                    let button = rect(r.right() - 196.0, y + 14.0, 180.0, 32.0);
                    match row {
                        Row::Toggle(_, _, field) => {
                            st.ui.toggle(c, t, id, rect(r.right() - 76.0, y, 60.0, 60.0), *field(&mut s));
                        }
                        Row::Choice(_, values, field) => {
                            let v = values[(*field(&mut s) as usize).min(values.len() - 1)];
                            st.ui.text_button(c, t, id, button, tr(v.0, v.1), Look::Standard);
                        }
                        _ => st.ui.text_button(c, t, id, rect(button.right() - 100.0, button.y, 100.0, 32.0), tr("Change", "Ändern"), Look::Standard),
                    }
                }
                y += 64.0;
            }
            let about = format!("Mellowcap {}", env!("CARGO_PKG_VERSION"));
            c.text(&about, rect(x, y + 12.0, w, 24.0), CAPTION, t.text2, Align::Left);
            y += 48.0;
        });
        st.scroll_max = (y + st.scroll - client.h).max(0.0);
        st.scroll = st.scroll.min(st.scroll_max);
        st.ui.block(rect(0.0, 0.0, client.w, BAR));
        st.ui.icon_button(c, t, BACK, rect(8.0, 4.0, 40.0, 40.0), icon::BACK, Look::Subtle, tr("Back", "Zurück"));
        c.text(tr("Settings", "Einstellungen"), rect(58.0, 4.0, 400.0, 40.0), Font { size: 18.0, bold: true }, t.text, Align::Left);
        st.ui.tooltip(c, t, client);
    }

    fn option(&self, index: u32) {
        let rows = rows();
        let Some(row) = rows.get(index as usize) else { return };
        match row {
            Row::Toggle(_, _, field) => app::update_settings(|s| {
                let v = field(s);
                *v = !*v;
            }),
            Row::Choice(_, values, field) => {
                let n = values.len() as u32;
                app::update_settings(|s| {
                    let v = field(s);
                    *v = (*v + 1) % n;
                });
                self.theme_changed();
            }
            Row::ShotsFolder | Row::RecordingsFolder => {
                if let Some(p) = shell::file_dialog(self.hwnd(), Dialog::Folder) {
                    let p = p.to_string_lossy().into_owned();
                    let shots = matches!(row, Row::ShotsFolder);
                    app::update_settings(|s| if shots { s.shots_folder = p } else { s.recordings_folder = p });
                }
            }
            Row::Heading(_) => {}
        }
    }
}

impl Handler for Editor {
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if self.hwnd().is_invalid() {
            return None;
        }
        let at = || {
            let (x, y) = mouse_pos(lp);
            (x as f32, y as f32)
        };
        match msg {
            WM_PAINT => {
                let _ = unsafe { ValidateRect(Some(hwnd), None) };
                self.paint();
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_SIZE => self.redraw(),
            WM_DPICHANGED => {
                self.scale.set((wp.0 & 0xffff) as f32 / 96.0);
                let r = unsafe { &*(lp.0 as *const RECT) };
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
                self.redraw();
            }
            WM_GETMINMAXINFO => {
                let info = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
                let s = self.scale.get();
                info.ptMinTrackSize = POINT { x: ((self.min_width() + 16.0) * s) as i32, y: (420.0 * s) as i32 };
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = at();
                self.mouse_down(x, y, msg == WM_LBUTTONDBLCLK);
            }
            WM_MBUTTONDOWN => {
                let (x, y) = at();
                unsafe { SetCapture(hwnd) };
                self.st.borrow_mut().drag = Drag::Pan(x, y);
            }
            WM_MOUSEMOVE => {
                let (x, y) = at();
                self.mouse_move(x, y);
            }
            WM_LBUTTONUP | WM_MBUTTONUP => {
                let (x, y) = at();
                self.mouse_up(x, y);
            }
            WM_MOUSELEAVE => {
                if self.st.borrow_mut().ui.mouse_leave() {
                    self.redraw();
                }
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta = (wp.0 >> 16) as i16 as f32 / 120.0;
                let horizontal = msg == WM_MOUSEHWHEEL;
                self.wheel(if horizontal { -delta } else { delta }, horizontal, mouse_pos(lp));
            }
            WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT => {
                self.cursor();
                return Some(LRESULT(1));
            }
            WM_KEYDOWN => {
                if !self.key(VIRTUAL_KEY(wp.0 as u16)) {
                    return None;
                }
            }
            WM_CHAR => {
                let text = toolbox::char_input(wp.0 as u16);
                let typed = match (text, self.st.borrow_mut().marks.as_mut()) {
                    (Some(s), Some(a)) if a.is_editing_text() => {
                        a.type_text(&s);
                        true
                    }
                    _ => false,
                };
                if typed {
                    self.redraw();
                }
            }
            WM_TIMER => match wp.0 {
                TIMER_TIP => {
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_TIP) };
                    if self.st.borrow_mut().ui.show_tip() {
                        self.redraw();
                    }
                }
                TIMER_COPY => {
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_COPY) };
                    // Copying would end the text. The change after it copies again.
                    let editing = self.st.borrow().marks.as_ref().is_some_and(|a| a.is_editing_text());
                    if !editing {
                        self.copy(false);
                    }
                }
                TIMER_NOTE => {
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_NOTE) };
                    self.st.borrow_mut().note = None;
                    self.redraw();
                }
                _ => self.video_tick(),
            },
            WM_DROPFILES => {
                let drop = HDROP(wp.0 as _);
                let mut buf = [0u16; 1024];
                let n = unsafe { DragQueryFileW(drop, 0, Some(&mut buf)) } as usize;
                unsafe { DragFinish(drop) };
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
                if n > 0
                    && self.confirm_discard()
                    && let Some(app) = self.app.upgrade()
                {
                    app::defer(move || app.open_file(&path));
                }
            }
            WM_CLOSE => {
                if self.confirm_discard() {
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
            WM_DESTROY => {
                if let Ok(mut st) = self.st.try_borrow_mut() {
                    st.video = None;
                }
                app::defer({
                    let hwnd = hwnd.0 as isize;
                    move || {
                        if let Some(a) = app::app() {
                            a.editor_closed(HWND(hwnd as _));
                        }
                    }
                });
                return None;
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

impl Editor {
    fn video_tick(&self) {
        let (failed, playing) = {
            let st = self.st.borrow();
            let Some(v) = &st.video else {
                let _ = unsafe { KillTimer(Some(self.hwnd()), TIMER_VIDEO) };
                return;
            };
            // Playback of a trimmed selection stops at its end.
            if let Some((_, end)) = v.trim
                && v.player.is_playing()
                && v.player.time() >= end
            {
                v.player.pause();
            }
            (v.player.failed(), v.player.is_playing() || v.player.poll() || st.drag != Drag::None)
        };
        if failed {
            {
                let mut st = self.st.borrow_mut();
                st.video = None;
                st.path = None;
            }
            self.note(player::error_text());
        } else if playing && unsafe { IsWindowVisible(self.hwnd()).as_bool() } {
            self.redraw();
        }
    }
}
