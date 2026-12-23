//! The full screen selection overlay: one window per monitor over a frozen desktop.

use crate::annot::{Annotator, Tool};
use crate::capture::{self, Frame, Pending, intersect, union};
use crate::gpu::Gpu;
use crate::image::Image;
use crate::settings::{Settings, tr};
use crate::toolbox;
use crate::ui::*;
use crate::win::{self, Create, Handler, mouse_pos, set_cursor};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::Graphics::Gdi::{GetUpdateRect, InvalidateRect, ValidateRect};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;
use windows_numerics::Matrix3x2;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Snip,
    Record,
    Text,
    Color,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Shape {
    Rect,
    Window,
    Full,
    Free,
}

impl Shape {
    pub fn from_setting(v: u32) -> Shape {
        match v {
            1 => Shape::Window,
            3 => Shape::Free,
            _ => Shape::Rect,
        }
    }
    pub fn icon(self) -> char {
        match self {
            Shape::Rect => icon::RECTANGLE,
            Shape::Window => icon::WINDOW,
            Shape::Full => icon::FULLSCREEN,
            Shape::Free => icon::FREEFORM,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Shape::Rect => tr("Rectangle", "Rechteck"),
            Shape::Window => tr("Window", "Fenster"),
            Shape::Full => tr("Full screen", "Vollbild"),
            Shape::Free => tr("Freeform", "Freihandform"),
        }
    }
}

pub struct RecordRequest {
    pub monitor: capture::Monitor,
    /// Virtual desktop coordinates, inside the monitor.
    pub rect: RECT,
    pub mic: bool,
    pub audio: bool,
    /// Keep HDR if the monitor shows it.
    pub hdr: bool,
}

pub enum Outcome {
    Cancel,
    Image(Image),
    /// The marked-up image, plus whether to save under a chosen name or open the editor.
    Markup(Image, MarkupAction),
    Text(Image),
    Color([u8; 3]),
    Record(RecordRequest),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum MarkupAction {
    Copy,
    SaveAs,
    Edit,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Waiting for or drawing a selection.
    Select,
    /// The selection stays and can be adjusted, marked up or recorded.
    Adjust,
    Countdown(u32),
}

#[derive(Clone, Copy, PartialEq)]
enum Grab {
    None,
    /// Drawing a new selection from this point.
    New(POINT),
    /// Moving the selection.
    Move(POINT),
    /// Resizing: which edges follow the mouse (left, top, right, bottom).
    Edges(bool, bool, bool, bool),
    Markup,
}

#[derive(Clone, Copy, PartialEq)]
enum Popup {
    None,
    Shapes,
    Style,
    MarkShapes,
}

struct State {
    mode: Mode,
    shape: Shape,
    quick_markup: bool,
    phase: Phase,
    grab: Grab,
    popup: Popup,
    selection: Option<RECT>,
    path: Vec<POINT>,
    hover: Option<RECT>,
    mouse: POINT,
    ui: Ui,
    /// View that carries the toolbar.
    host: usize,
    mic: bool,
    audio: bool,
    markup: Option<Annotator>,
}

struct View {
    overlay: OnceCell<Weak<Overlay>>,
    index: Cell<usize>,
    rect: RECT,
    scale: f32,
    hwnd: Cell<HWND>,
    surface: OnceCell<Surface>,
    frozen: OnceCell<ID2D1Bitmap1>,
}

type Done = Box<dyn FnOnce(Outcome)>;

/// Windows that are closed again unless the overlay takes them over.
#[derive(Default)]
struct Windows(Vec<HWND>);

impl Drop for Windows {
    fn drop(&mut self) {
        for h in &self.0 {
            let _ = unsafe { DestroyWindow(*h) };
        }
    }
}

pub struct Overlay {
    gpu: Rc<Gpu>,
    frames: Vec<Frame>,
    views: RefCell<Vec<Rc<View>>>,
    windows: Vec<RECT>,
    theme: Theme,
    st: RefCell<State>,
    /// SDR copy of each monitor for the colour picker, made on first use.
    sdr: RefCell<Vec<Option<Rc<Image>>>>,
    done: RefCell<Option<Done>>,
    settings: Settings,
}

const ID_SNIP: u32 = 1;
const ID_RECORD: u32 = 2;
const ID_SHAPE: u32 = 3;
const ID_MARKUP: u32 = 4;
const ID_TEXT: u32 = 5;
const ID_COLOR: u32 = 6;
const ID_CLOSE: u32 = 7;
const ID_START: u32 = 8;
const ID_MIC: u32 = 9;
const ID_AUDIO: u32 = 10;
const ID_COPY: u32 = 11;
const ID_SAVE: u32 = 12;
const ID_EDIT: u32 = 13;
const ID_SHAPES: u32 = 20;
const TIMER_TIP: usize = 1;
const TIMER_COUNT: usize = 2;

struct Inert;

impl Handler for Inert {
    fn message(&self, _: HWND, _: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        None
    }
}

/// Shows a tiny window outside of the screen once, so that fonts, shaders and system libraries
/// are loaded before the first snip.
pub fn warm_up(gpu: &Rc<Gpu>) -> Result<()> {
    let hwnd = win::create(
        Rc::new(Inert),
        Create {
            class: win::CLASS,
            title: "",
            ex: WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            style: WS_POPUP,
            rect: RECT { left: -32000, top: -32000, right: -31900, bottom: -31900 },
            parent: None,
        },
    )?;
    let surface = Surface::new(gpu, hwnd, 100, 100, None)?;
    surface.paint(1.0, |c| {
        c.fill_round(rect(0.0, 0.0, 90.0, 90.0), 8.0, rgb(0x2c2c2c));
        c.text("Mellowcap 0123456789", rect(0.0, 0.0, 90.0, 20.0), BODY, rgb(0xffffff), Align::Center);
        c.icon('\u{e8c8}', rect(0.0, 20.0, 40.0, 40.0), 16.0, rgb(0xffffff));
    })?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        surface.pace();
        DestroyWindow(hwnd)
    }
}

impl Overlay {
    /// Shows the overlay as soon as the screen is frozen. The windows are made while the capture
    /// still waits for the pictures. `done` runs once, after the overlay is gone.
    pub fn open(
        gpu: &Rc<Gpu>,
        pending: Pending,
        settings: &Settings,
        mode: Mode,
        shape: Shape,
        done: Done,
    ) -> Result<Rc<Overlay>> {
        let mut windows = Windows::default();
        let below = window_rects();
        let theme = Theme::new(settings.dark());
        let mut made = Vec::new();
        for m in pending.monitors() {
            let view = Rc::new(View {
                overlay: OnceCell::new(),
                index: Cell::new(0),
                rect: m.rect,
                scale: m.scale(),
                hwnd: Cell::default(),
                surface: OnceCell::new(),
                frozen: OnceCell::new(),
            });
            let hwnd = win::create(
                view.clone(),
                Create {
                    class: win::CLASS,
                    title: "Mellowcap",
                    ex: WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                    style: WS_POPUP,
                    rect: m.rect,
                    parent: None,
                },
            )?;
            windows.0.push(hwnd);
            view.hwnd.set(hwnd);
            win::dwm_flag(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, 1);
            win::dwm_flag(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0);
            let surface = Surface::new(gpu, hwnd, m.width(), m.height(), m.hdr.then_some(m.white))?;
            made.push((view, surface));
        }

        let mut frames = Vec::new();
        let mut views = Vec::new();
        for ((view, mut surface), frame) in made.into_iter().zip(pending.finish(gpu)?) {
            // Without a picture, `windows` closes the window again.
            let Some(f) = frame else { continue };
            let m = &f.monitor;
            if f.float != m.hdr {
                // A window can only have one surface at a time.
                drop(surface);
                surface = Surface::new(gpu, view.hwnd.get(), m.width(), m.height(), f.float.then_some(m.white))?;
            }
            let _ = view.frozen.set(frozen_bitmap(&surface.dc, &f)?);
            let _ = view.surface.set(surface);
            view.index.set(frames.len());
            views.push(view);
            frames.push(f);
        }
        let mouse = win::cursor_pos();
        let host = frames
            .iter()
            .position(|f| contains(f.monitor.rect, mouse))
            .or_else(|| frames.iter().position(|f| f.monitor.primary))
            .unwrap_or(0);
        let overlay = Rc::new(Overlay {
            gpu: gpu.clone(),
            windows: below,
            theme,
            sdr: RefCell::new(vec![None; frames.len()]),
            frames,
            views: RefCell::new(views.clone()),
            st: RefCell::new(State {
                mode,
                shape,
                quick_markup: false,
                phase: Phase::Select,
                grab: Grab::None,
                popup: Popup::None,
                selection: None,
                path: Vec::new(),
                hover: None,
                mouse,
                ui: Ui::default(),
                host,
                mic: settings.record_mic,
                audio: settings.record_audio,
                markup: None,
            }),
            done: RefCell::new(None),
            settings: settings.clone(),
        });
        for v in &views {
            let _ = v.overlay.set(Rc::downgrade(&overlay));
            windows.0.retain(|h| *h != v.hwnd.get());
        }
        drop(windows);
        overlay.update_hover();
        // Draw before showing so the first visible frame is complete.
        for v in &views {
            overlay.paint(v)?;
        }
        unsafe { gpu.dcomp.Commit()? };
        *overlay.done.borrow_mut() = Some(done);
        for v in &views {
            let r = v.rect;
            unsafe {
                let _ = SetWindowPos(
                    v.hwnd.get(),
                    Some(HWND_TOPMOST),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
        win::take_foreground(views[host].hwnd.get());
        Ok(overlay)
    }

    fn view(&self, i: usize) -> Rc<View> {
        self.views.borrow()[i].clone()
    }

    pub fn cancel(&self) {
        self.finish(|_| Outcome::Cancel);
    }

    /// Hides the overlay, computes the result and reports it.
    fn finish(&self, result: impl FnOnce(&Self) -> Outcome) {
        let Some(done) = self.done.borrow_mut().take() else { return };
        let views = std::mem::take(&mut *self.views.borrow_mut());
        unsafe {
            let _ = ReleaseCapture();
            for v in &views {
                let _ = ShowWindow(v.hwnd.get(), SW_HIDE);
            }
        }
        let outcome = result(self);
        for v in &views {
            let _ = unsafe { DestroyWindow(v.hwnd.get()) };
        }
        done(outcome);
    }

    fn redraw(&self) {
        for v in self.views.borrow().iter() {
            let _ = unsafe { InvalidateRect(Some(v.hwnd.get()), None, false) };
        }
    }

    fn bounds(&self) -> RECT {
        self.frames.iter().map(|f| f.monitor.rect).reduce(union).unwrap_or_default()
    }

    fn update_hover(&self) {
        let st = &mut *self.st.borrow_mut();
        st.hover = (st.shape == Shape::Window && st.phase == Phase::Select && matches!(st.mode, Mode::Snip | Mode::Record))
            .then(|| self.windows.iter().copied().find(|r| contains(*r, st.mouse)))
            .flatten()
            .and_then(|r| intersect(r, self.bounds()));
    }

    // --- results ---------------------------------------------------------------------------

    fn cut(&self, rect: RECT) -> Outcome {
        let hdr = self.settings.hdr_shots && self.st.borrow().mode == Mode::Snip;
        match capture::cut(&self.gpu, &self.frames, rect, hdr) {
            Ok(img) => Outcome::Image(img),
            Err(e) => {
                crate::log!("cut failed: {e}");
                Outcome::Cancel
            }
        }
    }

    /// A selection is complete.
    fn accept(self: &Rc<Self>, rect: RECT) {
        let (mode, markup) = {
            let st = self.st.borrow();
            (st.mode, st.quick_markup)
        };
        match mode {
            Mode::Text => self.finish(|o| match o.cut(rect) {
                Outcome::Image(i) => Outcome::Text(i),
                other => other,
            }),
            Mode::Record => {
                // A recording comes from a single monitor.
                let centre = POINT { x: (rect.left + rect.right) / 2, y: (rect.top + rect.bottom) / 2 };
                let m = self.monitor_at(centre);
                let mut st = self.st.borrow_mut();
                st.selection = intersect(rect, self.frames[m].monitor.rect);
                st.host = m;
                st.phase = Phase::Adjust;
                drop(st);
                self.redraw();
            }
            _ if markup => {
                if let Outcome::Image(img) = self.cut(rect) {
                    let mut st = self.st.borrow_mut();
                    st.host = self.monitor_at(st.mouse);
                    st.selection = Some(rect);
                    st.phase = Phase::Adjust;
                    let mut a = Annotator::new(img, &self.settings);
                    a.set_tool(Tool::Pen);
                    st.markup = Some(a);
                }
                self.redraw();
            }
            _ => self.finish(|o| o.cut(rect)),
        }
    }

    fn accept_freeform(self: &Rc<Self>, path: Vec<POINT>) {
        let r = RECT {
            left: path.iter().map(|p| p.x).min().unwrap_or(0),
            top: path.iter().map(|p| p.y).min().unwrap_or(0),
            right: path.iter().map(|p| p.x).max().unwrap_or(0) + 1,
            bottom: path.iter().map(|p| p.y).max().unwrap_or(0) + 1,
        };
        let Some(r) = intersect(r, self.bounds()) else { return };
        self.finish(|o| match o.cut(r) {
            Outcome::Image(mut img) => {
                mask_polygon(&mut img, &path.iter().map(|p| (p.x - r.left, p.y - r.top)).collect::<Vec<_>>());
                Outcome::Image(img)
            }
            other => other,
        });
    }

    fn accept_markup(&self, action: MarkupAction) {
        let image = {
            let mut st = self.st.borrow_mut();
            let Some(a) = st.markup.as_mut() else { return };
            a.finish_text();
            a.export(&self.gpu)
        };
        match image {
            Ok(img) => self.finish(|_| Outcome::Markup(img, action)),
            Err(e) => crate::log!("markup export failed: {e}"),
        }
    }

    fn monitor_at(&self, p: POINT) -> usize {
        self.frames.iter().position(|f| contains(f.monitor.rect, p)).unwrap_or(0)
    }

    fn start_countdown(&self) {
        let host = {
            let mut st = self.st.borrow_mut();
            if st.mode != Mode::Record || st.phase != Phase::Adjust || st.selection.is_none() {
                return;
            }
            st.phase = Phase::Countdown(3);
            st.popup = Popup::None;
            st.host
        };
        unsafe { SetTimer(Some(self.view(host).hwnd.get()), TIMER_COUNT, 1000, None) };
        self.redraw();
    }

    fn countdown_tick(&self) {
        let left = {
            let mut st = self.st.borrow_mut();
            let Phase::Countdown(n) = st.phase else { return };
            st.phase = Phase::Countdown(n - 1);
            n - 1
        };
        if left > 0 {
            return self.redraw();
        }
        let request = {
            let st = self.st.borrow();
            let rect = st.selection.unwrap_or_default();
            RecordRequest {
                monitor: self.frames[st.host].monitor.clone(),
                rect,
                mic: st.mic,
                audio: st.audio,
                hdr: self.settings.hdr_recordings,
            }
        };
        self.finish(|_| Outcome::Record(request));
    }

    fn sdr_image(&self, i: usize) -> Option<Rc<Image>> {
        let mut cache = self.sdr.borrow_mut();
        if cache[i].is_none() {
            let m = &self.frames[i].monitor;
            cache[i] = self.frames[i].read_sdr(&self.gpu, 0, 0, m.width(), m.height()).ok().map(Rc::new);
        }
        cache[i].clone()
    }

    fn pixel_at(&self, p: POINT) -> Option<[u8; 3]> {
        let i = self.monitor_at(p);
        let r = self.frames[i].monitor.rect;
        let px = self.sdr_image(i)?.pixel((p.x - r.left) as u32, (p.y - r.top) as u32);
        Some([px[2], px[1], px[0]])
    }

    // --- commands --------------------------------------------------------------------------

    fn command(self: &Rc<Self>, id: u32) {
        let mut accept = None;
        {
            let st = &mut *self.st.borrow_mut();
            let popup = std::mem::replace(&mut st.popup, Popup::None);
            match id {
                ID_SNIP | ID_RECORD | ID_TEXT | ID_COLOR => {
                    let mode = match id {
                        ID_RECORD => Mode::Record,
                        ID_TEXT if st.mode != Mode::Text => Mode::Text,
                        ID_COLOR if st.mode != Mode::Color => Mode::Color,
                        _ => Mode::Snip,
                    };
                    st.mode = mode;
                    st.phase = Phase::Select;
                    st.selection = None;
                    st.markup = None;
                    if mode == Mode::Record && st.shape == Shape::Free {
                        st.shape = Shape::Rect;
                    }
                }
                ID_SHAPE if popup != Popup::Shapes => st.popup = Popup::Shapes,
                ID_MARKUP => st.quick_markup = !st.quick_markup,
                ID_MIC => st.mic = !st.mic,
                ID_AUDIO => st.audio = !st.audio,
                i if (ID_SHAPES..ID_SHAPES + 4).contains(&i) => {
                    let shape = [Shape::Rect, Shape::Window, Shape::Full, Shape::Free][(i - ID_SHAPES) as usize];
                    if shape == Shape::Full {
                        accept = Some(if st.mode == Mode::Record {
                            self.frames[st.host].monitor.rect
                        } else {
                            self.bounds()
                        });
                    } else {
                        st.shape = shape;
                        crate::app::remember_shape(shape);
                    }
                    st.phase = Phase::Select;
                    st.selection = None;
                }
                i if i >= toolbox::FIRST => {
                    if let Some(a) = st.markup.as_mut() {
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
        }
        match id {
            ID_CLOSE => return self.cancel(),
            ID_START => return self.start_countdown(),
            ID_COPY => return self.accept_markup(MarkupAction::Copy),
            ID_SAVE => return self.accept_markup(MarkupAction::SaveAs),
            ID_EDIT => return self.accept_markup(MarkupAction::Edit),
            _ => {}
        }
        if let Some(r) = accept {
            return self.accept(r);
        }
        self.update_hover();
        self.redraw();
    }

    // --- input -----------------------------------------------------------------------------

    fn mouse_down(self: &Rc<Self>, v: &View, p: POINT) {
        let ui_hit = {
            let st = &mut *self.st.borrow_mut();
            st.mouse = p;
            let hit = v.index.get() == st.host && {
                let (x, y) = v.dip(p);
                st.ui.mouse_down(x, y)
            };
            if !hit {
                st.popup = Popup::None;
            }
            hit
        };
        if ui_hit {
            self.slide(v, p);
            return self.redraw();
        }
        unsafe { SetCapture(v.hwnd.get()) };
        let st = &mut *self.st.borrow_mut();
        match st.phase {
            Phase::Countdown(_) => {}
            Phase::Adjust => {
                let sel = st.selection.unwrap_or_default();
                if let Some(a) = st.markup.as_mut() {
                    if contains(sel, p) {
                        a.mouse_down(((p.x - sel.left) as f32, (p.y - sel.top) as f32), 5.0 * v.scale);
                        st.grab = Grab::Markup;
                    }
                } else {
                    st.grab = match hit_edges(sel, p, (8.0 * v.scale) as i32) {
                        Some((l, t, r, b)) => Grab::Edges(l, t, r, b),
                        None if contains(sel, p) => Grab::Move(p),
                        None => {
                            st.phase = Phase::Select;
                            st.selection = None;
                            Grab::New(p)
                        }
                    };
                }
            }
            Phase::Select => {
                if st.mode != Mode::Color && (st.shape != Shape::Window || st.mode == Mode::Text) {
                    st.grab = Grab::New(p);
                    st.path = vec![p];
                }
            }
        }
        self.redraw();
    }

    /// Follows the mouse on the thickness slider.
    fn slide(&self, v: &View, p: POINT) -> bool {
        let st = &mut *self.st.borrow_mut();
        let (x, _) = v.dip(p);
        match (st.ui.pressed, st.ui.rect_of(toolbox::SLIDER), st.markup.as_mut()) {
            (Some(toolbox::SLIDER), Some(r), Some(a)) => {
                toolbox::slide(a, r, x);
                true
            }
            _ => false,
        }
    }

    fn mouse_move(&self, v: &View, p: POINT) {
        if self.slide(v, p) {
            return self.redraw();
        }
        let mut dirty;
        {
            let st = &mut *self.st.borrow_mut();
            st.mouse = p;
            let (x, y) = v.dip(p);
            dirty = if v.index.get() == st.host && st.grab == Grab::None {
                let changed = st.ui.mouse_move(x, y);
                if changed && st.ui.hover.is_some() {
                    unsafe { SetTimer(Some(v.hwnd.get()), TIMER_TIP, 600, None) };
                }
                changed
            } else {
                st.ui.mouse_leave()
            };
            let b = self.bounds();
            let host = self.frames[st.host].monitor.rect;
            let limit = if st.mode == Mode::Record { host } else { b };
            match st.grab {
                Grab::New(start) => {
                    let area = if st.mode == Mode::Record { self.frames[self.monitor_at(start)].monitor.rect } else { b };
                    st.selection = selection(start, p, area, win::key_down(VK_SHIFT));
                    if st.shape == Shape::Free && st.path.last().is_none_or(|l| *l != p) {
                        st.path.push(p);
                    }
                    dirty = true;
                }
                Grab::Move(from) => {
                    let s = st.selection.unwrap_or_default();
                    let dx = (p.x - from.x).clamp(limit.left - s.left, limit.right - s.right);
                    let dy = (p.y - from.y).clamp(limit.top - s.top, limit.bottom - s.bottom);
                    st.selection =
                        Some(RECT { left: s.left + dx, top: s.top + dy, right: s.right + dx, bottom: s.bottom + dy });
                    st.grab = Grab::Move(POINT { x: from.x + dx, y: from.y + dy });
                    dirty = true;
                }
                Grab::Edges(l, t, r, b) => {
                    let mut s = st.selection.unwrap_or_default();
                    const MIN: i32 = 16;
                    if l {
                        s.left = p.x.clamp(limit.left, s.right - MIN);
                    }
                    if t {
                        s.top = p.y.clamp(limit.top, s.bottom - MIN);
                    }
                    if r {
                        s.right = p.x.clamp(s.left + MIN, limit.right);
                    }
                    if b {
                        s.bottom = p.y.clamp(s.top + MIN, limit.bottom);
                    }
                    st.selection = Some(s);
                    dirty = true;
                }
                Grab::Markup => {
                    let s = st.selection.unwrap_or_default();
                    if let Some(a) = st.markup.as_mut() {
                        a.mouse_move(
                            ((p.x - s.left) as f32, (p.y - s.top) as f32),
                            win::key_down(VK_SHIFT),
                            5.0 * v.scale,
                        );
                    }
                    dirty = true;
                }
                Grab::None => dirty |= st.mode == Mode::Color,
            }
        }
        let before = self.st.borrow().hover;
        self.update_hover();
        if dirty || before != self.st.borrow().hover {
            self.redraw();
        }
    }

    fn mouse_up(self: &Rc<Self>, v: &View, p: POINT) {
        let _ = unsafe { ReleaseCapture() };
        let (x, y) = v.dip(p);
        let (clicked, over_ui, grab) = {
            let st = &mut *self.st.borrow_mut();
            let over_ui = v.index.get() == st.host && st.ui.hit(x, y).is_some();
            (st.ui.mouse_up(x, y), over_ui, std::mem::replace(&mut st.grab, Grab::None))
        };
        if let Some(id) = clicked {
            return self.command(id);
        }
        let (mode, shape, phase, sel, hover) = {
            let st = self.st.borrow();
            (st.mode, st.shape, st.phase, st.selection, st.hover)
        };
        match grab {
            Grab::New(_) if shape == Shape::Free && mode == Mode::Snip => {
                let path = std::mem::take(&mut self.st.borrow_mut().path);
                self.st.borrow_mut().selection = None;
                if path.len() > 3 {
                    return self.accept_freeform(path);
                }
            }
            Grab::New(_) => {
                self.st.borrow_mut().selection = None;
                // Ignore accidental clicks.
                if let Some(r) = sel.filter(|r| r.right - r.left > 2 && r.bottom - r.top > 2) {
                    return self.accept(r);
                }
            }
            Grab::Markup => {
                if let Some(a) = self.st.borrow_mut().markup.as_mut() {
                    a.mouse_up();
                }
            }
            Grab::None if !over_ui && phase == Phase::Select => {
                if mode == Mode::Color {
                    if let Some(c) = self.pixel_at(p) {
                        return self.finish(|_| Outcome::Color(c));
                    }
                } else if let Some(r) = hover {
                    return self.accept(r);
                }
            }
            _ => {}
        }
        self.redraw();
    }

    fn key(self: &Rc<Self>, vk: VIRTUAL_KEY) {
        let ctrl = win::key_down(VK_CONTROL);
        let shift = win::key_down(VK_SHIFT);
        {
            let st = &mut *self.st.borrow_mut();
            if let Some(a) = st.markup.as_mut().filter(|a| a.is_editing_text()) {
                if vk == VK_ESCAPE {
                    a.finish_text();
                    return self.redraw();
                }
                if a.text_key(vk.0) {
                    return self.redraw();
                }
                if !ctrl {
                    return;
                }
            }
        }
        match vk {
            VK_ESCAPE => {
                let st = &mut *self.st.borrow_mut();
                if st.popup != Popup::None {
                    st.popup = Popup::None;
                } else if let Grab::New(_) = st.grab {
                    st.grab = Grab::None;
                    st.selection = None;
                    st.path.clear();
                } else {
                    // The borrow must end before the overlay is torn down.
                    crate::app::defer({
                        let this = self.clone();
                        move || this.cancel()
                    });
                    return;
                }
                self.redraw();
            }
            VK_TAB => {
                self.st.borrow_mut().ui.tab(shift);
                self.redraw();
            }
            VK_RETURN | VK_SPACE => {
                let focus = self.st.borrow().ui.focus;
                let (phase, mode) = (self.st.borrow().phase, self.st.borrow().mode);
                if let Some(id) = focus {
                    self.command(id);
                } else if phase == Phase::Adjust && mode == Mode::Record {
                    self.start_countdown();
                } else if phase == Phase::Adjust {
                    self.accept_markup(MarkupAction::Copy);
                } else if phase == Phase::Select {
                    // Keyboard selection: Enter presses and releases the mouse button.
                    let p = win::cursor_pos();
                    let v = self.view(self.monitor_at(p));
                    if matches!(self.st.borrow().grab, Grab::New(_)) || self.st.borrow().shape == Shape::Window {
                        self.mouse_up(&v, p);
                    } else {
                        self.mouse_down(&v, p);
                    }
                }
            }
            VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => {
                let step = if shift { 10 } else { 1 };
                let p = win::cursor_pos();
                let (dx, dy) = match vk {
                    VK_LEFT => (-step, 0),
                    VK_RIGHT => (step, 0),
                    VK_UP => (0, -step),
                    _ => (0, step),
                };
                let _ = unsafe { SetCursorPos(p.x + dx, p.y + dy) };
            }
            VK_DELETE => {
                if let Some(a) = self.st.borrow_mut().markup.as_mut() {
                    a.delete_selected();
                }
                self.redraw();
            }
            VK_Z | VK_Y if ctrl => {
                if let Some(a) = self.st.borrow_mut().markup.as_mut() {
                    if vk == VK_Z && !shift { a.undo() } else { a.redo() }
                }
                self.redraw();
            }
            VK_C if ctrl => self.accept_markup(MarkupAction::Copy),
            VK_S if ctrl => self.accept_markup(MarkupAction::SaveAs),
            _ => {}
        }
    }

    fn cursor(&self, v: &View) {
        let st = self.st.borrow();
        let (x, y) = v.dip(st.mouse);
        let id = if v.index.get() == st.host && st.ui.hit(x, y).is_some() {
            IDC_ARROW
        } else if st.phase == Phase::Adjust && st.markup.is_none() {
            let sel = st.selection.unwrap_or_default();
            match hit_edges(sel, st.mouse, (8.0 * v.scale) as i32) {
                Some((true, true, ..)) | Some((_, _, true, true)) => IDC_SIZENWSE,
                Some((true, _, _, true)) | Some((_, true, true, _)) => IDC_SIZENESW,
                Some((true, ..)) | Some((_, _, true, _)) => IDC_SIZEWE,
                Some(_) => IDC_SIZENS,
                None if contains(sel, st.mouse) => IDC_SIZEALL,
                None => IDC_CROSS,
            }
        } else if st.shape == Shape::Window && st.phase == Phase::Select && st.mode != Mode::Color && st.mode != Mode::Text {
            IDC_ARROW
        } else {
            IDC_CROSS
        };
        set_cursor(id);
    }

    // --- painting --------------------------------------------------------------------------

    /// Repaints all windows that need it and shows them together.
    fn paint_all(&self) -> Result<()> {
        let views = self.views.borrow().clone();
        let Some(surface) = views.first().and_then(|v| v.surface.get()) else { return Ok(()) };
        surface.pace();
        for v in &views {
            let hwnd = v.hwnd.get();
            if unsafe { GetUpdateRect(hwnd, None, false) }.as_bool() {
                let _ = unsafe { ValidateRect(Some(hwnd), None) };
                self.paint(v)?;
            }
        }
        surface.commit()
    }

    fn paint(&self, v: &View) -> Result<()> {
        let (Some(surface), Some(frozen)) = (v.surface.get(), v.frozen.get()) else { return Ok(()) };
        surface.render(v.scale, |c| {
            let st = &mut *self.st.borrow_mut();
            self.paint_scene(v, c, st, frozen);
            c.dip();
            if v.index.get() == st.host {
                st.ui.begin();
                if st.grab == Grab::None || st.grab == Grab::Markup {
                    self.paint_toolbar(v, c, st);
                }
            }
        })
    }

    fn paint_scene(&self, v: &View, c: &Canvas, st: &mut State, frozen: &ID2D1Bitmap1) {
        // Recording shows the live desktop underneath, everything else the frozen image.
        let live = st.mode == Mode::Record;
        let origin = (v.rect.left, v.rect.top);
        let local = |r: RECT| {
            rect(
                (r.left - origin.0) as f32,
                (r.top - origin.1) as f32,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            )
        };
        let full = local(v.rect);
        c.pixels(0.0, 0.0);
        let bitmap = |r: Rect| unsafe {
            c.dc.DrawBitmap(
                frozen,
                Some(&r.d2d()),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                Some(&r.d2d()),
                None,
            )
        };
        if !live {
            bitmap(full);
        }
        if st.mode == Mode::Color {
            return self.paint_magnifier(v, c, st);
        }
        // Blending happens in linear light on HDR surfaces, which needs a stronger alpha.
        let dim = if c.white.is_some() { 1.0 - 0.55f32.powf(2.2) } else { 0.45 };
        c.fill(full, rgb(0).alpha(dim));

        let hole = st.selection.or(st.hover);
        if st.shape == Shape::Free && st.mode == Mode::Snip && st.phase == Phase::Select {
            if st.path.len() > 2 && !live {
                let _ = self.paint_freeform(c, &st.path, origin, frozen);
            }
        } else if let Some(sel) = hole {
            let r = local(sel);
            if live {
                unsafe {
                    c.dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                    // Not fully transparent, so the window keeps receiving the mouse.
                    c.fill(r, rgb(0).alpha(0.004));
                    c.dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                }
            } else {
                bitmap(r);
            }
            if let Some(a) = &st.markup {
                c.clip(r, || a.draw(c, Matrix3x2::translation(r.x, r.y), true));
                c.pixels(0.0, 0.0);
            }
            let w = (1.5 * v.scale).round().max(1.0);
            c.stroke(r.inset(-w / 2.0), rgb(0xffffff), w);
            if st.phase == Phase::Adjust && st.markup.is_none() {
                let (mx, my) = r.center();
                let xs = [r.x, mx, r.right()];
                let ys = [r.y, my, r.bottom()];
                for (i, x) in xs.iter().enumerate() {
                    for (j, y) in ys.iter().enumerate() {
                        if (i, j) != (1, 1) {
                            c.ellipse(*x, *y, 5.0 * v.scale, 5.0 * v.scale, rgb(0xffffff));
                            c.ring(*x, *y, 5.0 * v.scale, rgb(0x5d5d5d), v.scale);
                        }
                    }
                }
            }
            if st.phase != Phase::Select || matches!(st.grab, Grab::New(_)) {
                self.paint_size(v, c, st, sel, r);
            }
            if let Phase::Countdown(n) = st.phase {
                c.dip();
                let (cx, cy) = r.center();
                let (cx, cy) = (cx / v.scale, cy / v.scale);
                c.ellipse(cx, cy, 56.0, 56.0, rgb(0).alpha(0.7));
                let area = rect(cx - 60.0, cy - 60.0, 120.0, 118.0);
                c.text(&n.to_string(), area, Font { size: 64.0, bold: true }, rgb(0xffffff), Align::Center);
            }
        }
    }

    fn paint_size(&self, v: &View, c: &Canvas, st: &State, sel: RECT, r: Rect) {
        if !contains(v.rect, POINT { x: st.mouse.x, y: st.mouse.y }) && st.phase == Phase::Select {
            return;
        }
        c.dip();
        let text = format!("{} \u{d7} {}", sel.right - sel.left, sel.bottom - sel.top);
        let (w, h) = c.measure(&text, CAPTION, 300.0);
        let (w, h) = (w + 16.0, h + 8.0);
        let (x, bottom) = (r.x / v.scale, r.bottom() / v.scale);
        let limit = (v.rect.bottom - v.rect.top) as f32 / v.scale;
        let y = if bottom + h + 8.0 > limit { bottom - h - 8.0 } else { bottom + 8.0 };
        let width = (v.rect.right - v.rect.left) as f32 / v.scale;
        let label = rect(x.clamp(4.0, width - w - 4.0), y, w, h);
        c.fill_round(label, 4.0, rgb(0x202020).alpha(0.9));
        c.text(&text, label, CAPTION, rgb(0xffffff), Align::Center);
        c.pixels(0.0, 0.0);
    }

    fn paint_freeform(&self, c: &Canvas, path: &[POINT], origin: (i32, i32), frozen: &ID2D1Bitmap1) -> Result<()> {
        unsafe {
            let g = c.gpu.d2d_factory.CreatePathGeometry()?;
            let sink = g.Open()?;
            let at = |p: &POINT| vec2((p.x - origin.0) as f32, (p.y - origin.1) as f32);
            sink.BeginFigure(at(&path[0]), D2D1_FIGURE_BEGIN_FILLED);
            for p in &path[1..] {
                sink.AddLine(at(p));
            }
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_CLAMP,
                extendModeY: D2D1_EXTEND_MODE_CLAMP,
                interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            };
            let brush = c.dc.CreateBitmapBrush(frozen, Some(&props), None)?;
            c.dc.FillGeometry(&g, &brush, None);
            c.dc.DrawGeometry(&g, c.brush(rgb(0xffffff)), 1.5 * c.scale, c.round);
            Ok(())
        }
    }

    fn paint_magnifier(&self, v: &View, c: &Canvas, st: &State) {
        if !contains(v.rect, st.mouse) {
            return;
        }
        let Some(img) = self.sdr_image(v.index.get()) else { return };
        const N: i32 = 13;
        const CELL: f32 = 10.0;
        c.dip();
        let (mx, my) = v.dip(st.mouse);
        let (px, py) = (st.mouse.x - v.rect.left, st.mouse.y - v.rect.top);
        let side = N as f32 * CELL;
        let (w, h) = ((v.rect.right - v.rect.left) as f32 / v.scale, (v.rect.bottom - v.rect.top) as f32 / v.scale);
        let x = if mx + 24.0 + side + 12.0 > w { mx - 24.0 - side } else { mx + 24.0 };
        let y = if my + 24.0 + side + 64.0 > h { my - 24.0 - side - 48.0 } else { my + 24.0 };
        c.panel(rect(x - 6.0, y - 6.0, side + 12.0, side + 54.0), 8.0, &self.theme);
        for j in 0..N {
            for i in 0..N {
                let (sx, sy) = (px + i - N / 2, py + j - N / 2);
                if sx < 0 || sy < 0 || sx >= img.width as i32 || sy >= img.height as i32 {
                    continue;
                }
                let p = img.pixel(sx as u32, sy as u32);
                let color = rgb((p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32);
                c.fill(rect(x + i as f32 * CELL, y + j as f32 * CELL, CELL, CELL), color);
            }
        }
        let mid = (N / 2) as f32 * CELL;
        c.stroke(rect(x + mid - 1.0, y + mid - 1.0, CELL + 2.0, CELL + 2.0), rgb(0), 1.0);
        c.stroke(rect(x + mid, y + mid, CELL, CELL), rgb(0xffffff), 1.0);
        let p = img.pixel(px.max(0) as u32, py.max(0) as u32);
        let color = [p[2], p[1], p[0]];
        let swatch = rgb((p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32);
        c.fill_round(rect(x, y + side + 10.0, 28.0, 28.0), 4.0, swatch);
        c.stroke_round(rect(x, y + side + 10.0, 28.0, 28.0), 4.0, self.theme.border, 1.0);
        let label = format_color(color, self.settings.color_format);
        c.text(&label, rect(x + 34.0, y + side + 8.0, side - 34.0, 32.0), CAPTION, self.theme.text, Align::Left);
    }

    fn paint_toolbar(&self, v: &View, c: &Canvas, st: &mut State) {
        let t = &self.theme;
        let bounds = rect(
            0.0,
            0.0,
            (v.rect.right - v.rect.left) as f32 / v.scale,
            (v.rect.bottom - v.rect.top) as f32 / v.scale,
        );
        if matches!(st.phase, Phase::Countdown(_)) {
            let r = rect(bounds.w / 2.0 - 80.0, 12.0, 160.0, 48.0);
            c.panel(r, 8.0, t);
            st.ui.text_button(c, t, ID_CLOSE, r.inset(6.0), tr("Cancel", "Abbrechen"), Look::Subtle);
            return;
        }
        if st.markup.is_some() {
            return self.paint_markup_toolbar(c, st, bounds);
        }
        let record = st.mode == Mode::Record;
        let adjusting = st.phase == Phase::Adjust;
        let start = tr("Start", "Starten");
        let start_w = if record && adjusting { c.measure(start, STRONG, 200.0).0 + 32.0 } else { 0.0 };
        const B: f32 = 40.0;
        const G: f32 = 4.0;
        const SEP: f32 = 9.0;
        let tools = if record { 2.0 } else { 3.0 };
        let mut w = 6.0 + 2.0 * B + 4.0 + SEP + 56.0 + SEP + tools * (B + G) + SEP + B + 6.0;
        if start_w > 0.0 {
            w += start_w + G + SEP;
        }
        let bar = rect((bounds.w - w) / 2.0, 12.0, w, 52.0);
        c.panel(bar, 8.0, t);
        let ui = &mut st.ui;
        ui.block(bar);
        let y = bar.y + 6.0;
        let mut x = bar.x + 6.0;
        let separator = |x: &mut f32| {
            c.fill(rect(*x + SEP / 2.0 - 0.5, bar.y + 12.0, 1.0, 28.0), t.border);
            *x += SEP;
        };
        let look = |on: bool| if on { Look::Checked } else { Look::Subtle };
        if start_w > 0.0 {
            ui.text_button(c, t, ID_START, rect(x, y + 4.0, start_w, 32.0), start, Look::Accent);
            x += start_w + G;
            separator(&mut x);
        }
        ui.icon_button(c, t, ID_SNIP, rect(x, y, B, B), icon::CAMERA, look(!record), tr("Snip", "Ausschneiden"));
        x += B + 4.0;
        ui.icon_button(c, t, ID_RECORD, rect(x, y, B, B), icon::VIDEO, look(record), tr("Record", "Aufzeichnen"));
        x += B;
        separator(&mut x);
        let tip = if record { tr("Recording area", "Aufzeichnungsbereich") } else { tr("Snipping area", "Ausschneidebereich") };
        ui.drop_button(c, t, ID_SHAPE, rect(x, y, 56.0, B), st.shape.icon(), Look::Subtle, tip);
        x += 56.0;
        separator(&mut x);
        if record {
            let (glyph, tip) = if st.mic {
                (icon::MIC, tr("Microphone on", "Mikrofon an"))
            } else {
                (icon::MIC_OFF, tr("Microphone off", "Mikrofon aus"))
            };
            ui.icon_button(c, t, ID_MIC, rect(x, y, B, B), glyph, look(st.mic), tip);
            x += B + G;
            let (glyph, tip) = if st.audio {
                (icon::VOLUME, tr("System audio on", "Systemaudio an"))
            } else {
                (icon::MUTE, tr("System audio off", "Systemaudio aus"))
            };
            ui.icon_button(c, t, ID_AUDIO, rect(x, y, B, B), glyph, look(st.audio), tip);
            x += B + G;
        } else {
            for (id, glyph, on, tip) in [
                (ID_MARKUP, icon::MARKUP, st.quick_markup, tr("Quick markup", "Schnelles Markup")),
                (ID_TEXT, icon::OCR, st.mode == Mode::Text, tr("Text extractor", "Textextraktion")),
                (ID_COLOR, icon::EYEDROPPER, st.mode == Mode::Color, tr("Color picker", "Farbauswahl")),
            ] {
                ui.icon_button(c, t, id, rect(x, y, B, B), glyph, look(on), tip);
                x += B + G;
            }
        }
        separator(&mut x);
        ui.icon_button(c, t, ID_CLOSE, rect(x, y, B, B), icon::CLOSE, Look::Subtle, tr("Close (Esc)", "Schließen (Esc)"));
        if st.popup == Popup::Shapes {
            let anchor = ui.rect_of(ID_SHAPE).unwrap_or_default();
            let mut shapes = vec![(0, Shape::Rect), (1, Shape::Window), (2, Shape::Full)];
            if !record {
                shapes.push((3, Shape::Free));
            }
            let items: Vec<MenuItem> = shapes
                .into_iter()
                .map(|(i, s)| menu_item(ID_SHAPES + i, s.icon(), s.label()).checked(s == st.shape))
                .collect();
            menu(ui, c, t, anchor, bounds, &items);
        }
        ui.tooltip(c, t, bounds);
    }

    fn paint_markup_toolbar(&self, c: &Canvas, st: &mut State, bounds: Rect) {
        let t = &self.theme;
        let Some(a) = st.markup.as_mut() else { return };
        let ui = &mut st.ui;
        let tools = toolbox::width(false);
        let w = tools + 12.0 + 4.0 * 44.0 + 9.0;
        let bar = rect((bounds.w - w) / 2.0, 12.0, w, 52.0);
        c.panel(bar, 8.0, t);
        ui.block(bar);
        toolbox::paint(ui, c, t, a, bar.x + 6.0, bar.y + 6.0, false);
        let mut x = bar.x + 6.0 + tools;
        c.fill(rect(x + 4.0, bar.y + 12.0, 1.0, 28.0), t.border);
        x += 9.0;
        for (id, glyph, tip) in [
            (ID_COPY, icon::COPY, tr("Copy (Ctrl + C)", "Kopieren (Strg + C)")),
            (ID_SAVE, icon::SAVE, tr("Save as (Ctrl + S)", "Speichern unter (Strg + S)")),
            (ID_EDIT, icon::MARKUP, tr("Open in editor", "Im Editor öffnen")),
            (ID_CLOSE, icon::CLOSE, tr("Discard screenshot (Esc)", "Screenshot verwerfen (Esc)")),
        ] {
            ui.icon_button(c, t, id, rect(x, bar.y + 6.0, 40.0, 40.0), glyph, Look::Subtle, tip);
            x += 44.0;
        }
        match st.popup {
            Popup::Style => toolbox::paint_style(ui, c, t, a, bounds),
            Popup::MarkShapes => toolbox::paint_shapes(ui, c, t, a, bounds),
            _ => {}
        }
        ui.tooltip(c, t, bounds);
    }
}

impl View {
    fn dip(&self, p: POINT) -> (f32, f32) {
        ((p.x - self.rect.left) as f32 / self.scale, (p.y - self.rect.top) as f32 / self.scale)
    }
}

impl Handler for View {
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let o = self.overlay.get()?.upgrade()?;
        o.done.borrow().as_ref()?;
        let point = || {
            let (x, y) = mouse_pos(lp);
            POINT { x: x + self.rect.left, y: y + self.rect.top }
        };
        match msg {
            WM_PAINT => {
                if let Err(e) = o.paint_all() {
                    crate::log!("overlay paint failed: {e}");
                    o.cancel();
                }
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => o.mouse_down(self, point()),
            WM_MOUSEMOVE => o.mouse_move(self, point()),
            WM_LBUTTONUP => o.mouse_up(self, point()),
            WM_RBUTTONUP => o.key(VK_ESCAPE),
            WM_SETCURSOR => {
                o.cursor(self);
                return Some(LRESULT(1));
            }
            WM_KEYDOWN => o.key(VIRTUAL_KEY(wp.0 as u16)),
            WM_CHAR => {
                let text = toolbox::char_input(wp.0 as u16);
                if let (Some(s), Some(a)) = (text, o.st.borrow_mut().markup.as_mut()) {
                    a.type_text(&s);
                }
                o.redraw();
            }
            WM_TIMER if wp.0 == TIMER_TIP => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_TIP) };
                if o.st.borrow_mut().ui.show_tip() {
                    o.redraw();
                }
            }
            WM_TIMER if wp.0 == TIMER_COUNT => o.countdown_tick(),
            WM_CLOSE | WM_DISPLAYCHANGE => o.cancel(),
            WM_ACTIVATE if wp.0 & 0xffff == WA_INACTIVE as usize => {
                // Another application took the foreground: get out of its way.
                let to = HWND(lp.0 as _);
                let ours = o.views.borrow().iter().any(|v| v.hwnd.get() == to);
                if !ours && !to.is_invalid() {
                    let o = o.clone();
                    crate::app::defer(move || o.cancel());
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn frozen_bitmap(dc: &ID2D1DeviceContext, f: &Frame) -> Result<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: if f.float { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM },
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    unsafe { dc.CreateBitmapFromDxgiSurface(&f.tex.cast::<IDXGISurface>()?, Some(&props)) }
}

pub fn contains(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

/// Rectangle spanned by a drag, including both end pixels, clipped to `limit`.
fn selection(a: POINT, b: POINT, limit: RECT, square: bool) -> Option<RECT> {
    let mut b = b;
    if square {
        let d = (b.x - a.x).abs().max((b.y - a.y).abs());
        b = POINT { x: a.x + d * (b.x - a.x).signum(), y: a.y + d * (b.y - a.y).signum() };
    }
    let r = RECT { left: a.x.min(b.x), top: a.y.min(b.y), right: a.x.max(b.x) + 1, bottom: a.y.max(b.y) + 1 };
    intersect(r, limit)
}

/// Which edges of `r` are within `d` pixels of `p`.
fn hit_edges(r: RECT, p: POINT, d: i32) -> Option<(bool, bool, bool, bool)> {
    let near = RECT { left: r.left - d, top: r.top - d, right: r.right + d, bottom: r.bottom + d };
    if !contains(near, p) {
        return None;
    }
    let (l, t) = ((p.x - r.left).abs() <= d, (p.y - r.top).abs() <= d);
    let e = (l, t, !l && (p.x - r.right).abs() <= d, !t && (p.y - r.bottom).abs() <= d);
    (e.0 || e.1 || e.2 || e.3).then_some(e)
}

/// Clears everything outside a closed polygon (even-odd rule), with 4x4 supersampled edges.
fn mask_polygon(img: &mut Image, path: &[(i32, i32)]) {
    const S: i32 = 4;
    let (w, h) = (img.width as usize, img.height as usize);
    let mut coverage = vec![0u16; w];
    let mut xs: Vec<f32> = Vec::new();
    for y in 0..h {
        coverage.fill(0);
        for sub in 0..S {
            let sy = y as f32 + (sub as f32 + 0.5) / S as f32;
            xs.clear();
            for i in 0..path.len() {
                let (a, b) = (path[i], path[(i + 1) % path.len()]);
                // Vertices sit at pixel centres.
                let (ay, by) = (a.1 as f32 + 0.5, b.1 as f32 + 0.5);
                if (ay <= sy) != (by <= sy) {
                    let t = (sy - ay) / (by - ay);
                    xs.push(a.0 as f32 + 0.5 + t * (b.0 - a.0) as f32);
                }
            }
            xs.sort_by(f32::total_cmp);
            for span in xs.chunks_exact(2) {
                let s = (span[0] * S as f32).round().max(0.0) as usize;
                let e = ((span[1] * S as f32).round() as usize).min(w * S as usize);
                for x in s..e {
                    coverage[x / S as usize] += 1;
                }
            }
        }
        for (x, c) in coverage.iter().enumerate() {
            let p = &mut img.data[(y * w + x) * 4..][..4];
            p[3] = (*c as u32 * 255 / (S * S) as u32) as u8;
            if p[3] == 0 {
                p.fill(0);
            }
        }
    }
}

pub fn format_color(c: [u8; 3], format: u32) -> String {
    let [r, g, b] = c;
    match format {
        1 => format!("rgb({r}, {g}, {b})"),
        2 => {
            let f = c.map(|v| v as f32 / 255.0);
            let (max, min) = (f[0].max(f[1]).max(f[2]), f[0].min(f[1]).min(f[2]));
            let (l, d) = ((max + min) / 2.0, max - min);
            let s = if d == 0.0 { 0.0 } else { d / (1.0 - (2.0 * l - 1.0).abs()) };
            let h = if d == 0.0 {
                0.0
            } else if max == f[0] {
                60.0 * ((f[1] - f[2]) / d).rem_euclid(6.0)
            } else if max == f[1] {
                60.0 * ((f[2] - f[0]) / d + 2.0)
            } else {
                60.0 * ((f[0] - f[1]) / d + 4.0)
            };
            format!("hsl({h:.0}, {:.0}%, {:.0}%)", s * 100.0, l * 100.0)
        }
        _ => format!("#{r:02X}{g:02X}{b:02X}"),
    }
}

/// Visible top level windows from front to back, without their drop shadows.
fn window_rects() -> Vec<RECT> {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let list = &mut *(lp.0 as *mut Vec<RECT>);
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
            let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || cloaked != 0
                || ex.contains(WS_EX_TRANSPARENT)
            {
                return true.into();
            }
            let mut name = [0u16; 32];
            let n = GetClassNameW(hwnd, &mut name) as usize;
            if matches!(String::from_utf16_lossy(&name[..n]).as_str(), "Progman" | "WorkerW") {
                return true.into();
            }
            let mut r = RECT::default();
            if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut r).cast(), 16).is_err() {
                let _ = GetWindowRect(hwnd, &mut r);
            }
            if r.right - r.left > 8 && r.bottom - r.top > 8 {
                list.push(r);
            }
        }
        true.into()
    }
    let mut list: Vec<RECT> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut list as isize)) };
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_formats() {
        assert_eq!(format_color([255, 0, 128], 0), "#FF0080");
        assert_eq!(format_color([1, 2, 3], 1), "rgb(1, 2, 3)");
        assert_eq!(format_color([255, 0, 0], 2), "hsl(0, 100%, 50%)");
        assert_eq!(format_color([0, 0, 255], 2), "hsl(240, 100%, 50%)");
        assert_eq!(format_color([255, 255, 255], 2), "hsl(0, 0%, 100%)");
    }

    #[test]
    fn selection_covers_both_ends_and_clips() {
        let limit = RECT { left: 0, top: -10, right: 100, bottom: 100 };
        let p = |x, y| POINT { x, y };
        let r = selection(p(20, 30), p(10, 5), limit, false).unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, 5, 21, 31));
        let r = selection(p(90, 90), p(200, 200), limit, false).unwrap();
        assert_eq!((r.right, r.bottom), (100, 100));
        let r = selection(p(10, 10), p(30, 15), limit, true).unwrap();
        assert_eq!((r.right - r.left, r.bottom - r.top), (21, 21));
    }

    #[test]
    fn freeform_mask_keeps_inside_only() {
        let mut img = Image::new(20, 20);
        img.data.fill(200);
        mask_polygon(&mut img, &[(2, 2), (17, 2), (17, 17), (2, 17)]);
        assert_eq!(img.pixel(10, 10), [200, 200, 200, 255]);
        assert_eq!(img.pixel(0, 0), [0, 0, 0, 0]);
        assert_eq!(img.pixel(19, 10)[3], 0);
        assert!((1..255).contains(&img.pixel(10, 2)[3]));
    }
}
