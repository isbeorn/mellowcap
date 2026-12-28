//! The full screen selection overlay: one window per monitor over a frozen desktop.

use crate::annot::{Annotator, Tool};
use crate::capture::{self, Cut, Frame, Keep, Monitor, Order, Shot, intersect, union};
use crate::gpu::Gpu;
use crate::image::{Image, rows};
use crate::layers::{self, Colors, Layers, Painter, Pictures, Scene};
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
use windows::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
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
    /// The same for a picture that only gets copied and saved.
    Shot(Shot),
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
    monitor: Monitor,
    rect: RECT,
    scale: f32,
    hwnd: Cell<HWND>,
    layers: OnceCell<Layers>,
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
    painter: Painter,
    /// In the order of the views. Empty until the screen is frozen.
    frames: OnceCell<Vec<Frame>>,
    pictures: RefCell<Pictures>,
    views: RefCell<Vec<Rc<View>>>,
    windows: OnceCell<Vec<RECT>>,
    theme: Theme,
    st: RefCell<State>,
    /// SDR copy of each monitor for the colour picker, made on first use.
    sdr: RefCell<Vec<Option<Rc<Image>>>>,
    /// See `Order::direct`.
    direct: bool,
    /// The selection at which the mouse rested last.
    early: RefCell<Option<Cut>>,
    done: RefCell<Option<Done>>,
    settings: Settings,
    /// What screenshots keep of HDR content unless they get marked up here.
    keep: Keep,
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
const TIMER_REST: usize = 3;

struct Inert;

impl Handler for Inert {
    fn message(&self, _: HWND, _: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        None
    }
}

/// Shows a tiny window outside of the screen once, so that fonts, shaders and system libraries
/// are loaded before the first snip.
pub fn warm_up(gpu: &Rc<Gpu>) -> Result<()> {
    let theme = Theme::new(true);
    let r = RECT { left: -32000, top: -32000, right: -31900, bottom: -31900 };
    let hwnd = window(Rc::new(Inert), r, WS_EX_NOACTIVATE)?;
    let layers = Layers::new(gpu, &Colors::new(gpu)?, hwnd, (100, 100), 1.0, None)?;
    let painter = Painter::new(gpu)?;
    layers.arrange(Scene { dim: true, ..Default::default() })?;
    layers.bar(gpu, &painter, |c| {
        c.panel(rect(8.0, 8.0, 80.0, 80.0), 8.0, &theme);
        c.text("Mellowcap 0123456789", rect(0.0, 0.0, 90.0, 20.0), BODY, theme.text, Align::Center);
        c.icon('\u{e8c8}', rect(0.0, 20.0, 40.0, 40.0), 16.0, theme.text);
    })?;
    unsafe {
        gpu.dcomp.Commit()?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        gpu.dcomp.WaitForCommitCompletion()?;
        DestroyWindow(hwnd)
    }
}

fn window(handler: Rc<dyn Handler>, rect: RECT, ex: WINDOW_EX_STYLE) -> Result<HWND> {
    win::create(
        handler,
        Create { class: win::CLASS, title: "Mellowcap", ex: STYLE | ex, style: WS_POPUP, rect, parent: None },
    )
}

const STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOREDIRECTIONBITMAP.0);
/// Lets the mouse through to what is below.
const GHOST: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0);

impl Overlay {
    /// Shows the selection at once and then calls `freeze` for the pictures of the monitors, in
    /// their order. Until it returns, captures don't see our windows and neither does the mouse,
    /// so nothing on screen reacts to them. `done` runs once: as soon as possible for an
    /// `Outcome::Shot`, otherwise after the overlay is gone.
    pub fn open(
        gpu: &Rc<Gpu>,
        monitors: Vec<Monitor>,
        settings: &Settings,
        mode: Mode,
        shape: Shape,
        keep: Keep,
        direct: bool,
        freeze: impl FnOnce(&[Monitor]) -> Result<Vec<Option<Frame>>>,
        done: Done,
    ) -> Result<Rc<Overlay>> {
        let mut windows = Windows::default();
        // Only needed at once if a window is highlighted from the start.
        let below = OnceCell::new();
        if shape == Shape::Window {
            let _ = below.set(window_rects());
        }
        let colors = Colors::new(gpu)?;
        let mut views = Vec::new();
        for (i, m) in monitors.iter().enumerate() {
            let view = Rc::new(View {
                overlay: OnceCell::new(),
                index: Cell::new(i),
                monitor: m.clone(),
                rect: m.rect,
                scale: m.scale(),
                hwnd: Cell::default(),
                layers: OnceCell::new(),
            });
            let hwnd = window(view.clone(), m.rect, GHOST)?;
            windows.0.push(hwnd);
            view.hwnd.set(hwnd);
            win::dwm_flag(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, 1);
            win::dwm_flag(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0);
            let _ = view.layers.set(Layers::new(gpu, &colors, hwnd, (m.width(), m.height()), m.scale(), m.hdr.then_some(m.white))?);
            views.push(view);
        }
        let mouse = win::cursor_pos();
        let overlay = Rc::new(Overlay {
            gpu: gpu.clone(),
            painter: Painter::new(gpu)?,
            windows: below,
            theme: Theme::new(settings.dark()),
            sdr: RefCell::new(vec![None; views.len()]),
            direct,
            early: Default::default(),
            frames: OnceCell::new(),
            pictures: Default::default(),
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
                host: host(&views, mouse),
                mic: settings.record_mic,
                audio: settings.record_audio,
                markup: None,
            }),
            views: RefCell::new(views),
            done: RefCell::new(None),
            settings: settings.clone(),
            keep,
        });
        for v in overlay.views.borrow().iter() {
            let _ = v.overlay.set(Rc::downgrade(&overlay));
        }
        overlay.update_hover();
        // Draw before showing so the first visible frame is complete.
        overlay.paint_views()?;
        let hidden = |h: &HWND| unsafe { SetWindowDisplayAffinity(*h, WDA_EXCLUDEFROMCAPTURE).is_ok() };
        // Windows refuses it on the desktop of the tests, where nothing is captured.
        // While a capture takes long, clicks would go to what is below for too long.
        let fast = monitors.iter().all(|m| m.is_fast(gpu));
        let early = fast && windows.0.iter().all(hidden) || cfg!(test);
        if early {
            overlay.show();
        }

        let mut frames = freeze(&monitors)?;
        overlay.windows.get_or_init(window_rects);
        // The window of a monitor without a picture closes again.
        let kept: Vec<Rc<View>> = overlay.views.borrow().iter().filter(|v| frames[v.index.get()].is_some()).cloned().collect();
        let changed = kept.len() < frames.len();
        frames.retain(Option::is_some);
        let frames: Vec<Frame> = frames.into_iter().flatten().collect();
        for (i, v) in kept.iter().enumerate() {
            v.index.set(i);
        }
        {
            let pairs: Vec<_> = kept.iter().filter_map(|v| v.layers.get()).zip(&frames).collect();
            *overlay.pictures.borrow_mut() = layers::show_pictures(gpu, &pairs)?;
        }
        let _ = overlay.frames.set(frames);
        *overlay.views.borrow_mut() = kept.clone();
        // Before the commit, which can wait for the compositor. Until then, clicks go to the
        // windows below.
        for v in &kept {
            let hwnd = v.hwnd.get();
            unsafe {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, STYLE.0 as isize);
            }
        }
        // Again even if they are visible, because it makes Windows look for the window under the
        // mouse and update the pointer.
        overlay.show();
        if changed {
            overlay.st.borrow_mut().host = host(&kept, mouse);
        }
        overlay.update_hover();
        overlay.arrange_views()?;
        if changed {
            overlay.paint_views()?;
        } else {
            unsafe { gpu.dcomp.Commit()? };
        }
        windows.0.retain(|h| !kept.iter().any(|v| v.hwnd.get() == *h));
        drop(windows);
        *overlay.done.borrow_mut() = Some(done);
        win::take_foreground(kept[overlay.st.borrow().host].hwnd.get());
        Ok(overlay)
    }

    fn show(&self) {
        for v in self.views.borrow().iter() {
            let (r, flags) = (v.rect, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED);
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let _ = unsafe { SetWindowPos(v.hwnd.get(), Some(HWND_TOPMOST), r.left, r.top, w, h, flags) };
        }
    }

    /// The pictures of the monitors. The overlay takes no input before it has them.
    pub fn frames(&self) -> &[Frame] {
        self.frames.get().map_or(&[], |f| f)
    }

    fn view(&self, i: usize) -> Rc<View> {
        self.views.borrow()[i].clone()
    }

    pub fn cancel(&self) {
        self.finish(|_| Outcome::Cancel);
    }

    /// Hides the overlay, computes the result and reports it.
    fn finish(&self, result: impl FnOnce(&Self) -> Outcome) {
        self.close(false, result);
    }

    /// Closing the windows takes Windows about 14 ms. A result that is `ready` doesn't wait for it.
    fn close(&self, ready: bool, result: impl FnOnce(&Self) -> Outcome) {
        let Some(done) = self.done.borrow_mut().take() else { return };
        let views = std::mem::take(&mut *self.views.borrow_mut());
        let mut left = Some((done, result));
        if ready && let Some((done, result)) = left.take() {
            done(result(self));
        }
        unsafe {
            let _ = ReleaseCapture();
            for v in &views {
                let _ = ShowWindow(v.hwnd.get(), SW_HIDE);
            }
        }
        let mut left = left.map(|(done, result)| (done, result(self)));
        // Others may open windows of their own.
        if let Some((done, shot)) = left.take_if(|(_, o)| matches!(o, Outcome::Shot(_))) {
            done(shot);
        }
        for v in &views {
            let _ = unsafe { DestroyWindow(v.hwnd.get()) };
        }
        drop(views);
        self.pictures.take();
        // The compositor gives the memory of the windows back with the next commit.
        let _ = unsafe { self.gpu.dcomp.Commit() };
        if let Some((done, outcome)) = left {
            done(outcome);
        }
    }

    fn redraw(&self) {
        for v in self.views.borrow().iter() {
            let _ = unsafe { InvalidateRect(Some(v.hwnd.get()), None, false) };
        }
    }

    fn bounds(&self) -> RECT {
        self.views.borrow().iter().map(|v| v.rect).reduce(union).unwrap_or_default()
    }

    fn update_hover(&self) {
        let st = &mut *self.st.borrow_mut();
        st.hover = (st.shape == Shape::Window && st.phase == Phase::Select && matches!(st.mode, Mode::Snip | Mode::Record))
            .then(|| self.windows.get()?.iter().copied().find(|r| contains(*r, st.mouse)))
            .flatten()
            .and_then(|r| intersect(r, self.bounds()));
    }

    // --- results ---------------------------------------------------------------------------

    fn order(&self, rect: RECT) -> Order {
        let st = self.st.borrow();
        let snip = st.mode == Mode::Snip;
        Order {
            rect,
            keep: match st.mode {
                Mode::Snip if st.quick_markup && self.keep == Keep::File => Keep::Colours,
                Mode::Snip => self.keep,
                _ => Keep::Nothing,
            },
            direct: self.direct && snip && !st.quick_markup && st.shape != Shape::Free,
        }
    }

    fn cut(&self, rect: RECT) -> Outcome {
        let order = self.order(rect);
        let early = self.early.take().filter(|c| c.order == order);
        cut(&self.gpu, self.frames(), order, early).unwrap_or_else(|e| {
            crate::log!("cut failed: {e}");
            Outcome::Cancel
        })
    }

    /// Starts to read back what would be the result if the button was released now. Reading
    /// takes longer than all the rest that happens then. Returns false to be called again.
    fn read_ahead(&self) -> bool {
        let rect = {
            let st = self.st.borrow();
            match st.grab {
                _ if !matches!(st.mode, Mode::Snip | Mode::Text) => None,
                Grab::New(_) if st.shape == Shape::Free && st.mode == Mode::Snip => self.around(&st.path),
                Grab::New(_) => st.selection,
                Grab::None => st.hover,
                _ => None,
            }
        };
        let Some(rect) = rect.filter(|_| !self.frames().is_empty()) else { return true };
        let (order, mut early) = (self.order(rect), self.early.borrow_mut());
        let result = match early.as_mut().filter(|c| c.order == order) {
            Some(c) => c.is_ready(&self.gpu, self.frames()),
            None => {
                // First gives the memory of the previous one back.
                *early = None;
                Cut::start(&self.gpu, self.frames(), order).map(|c| *early = Some(c)).map(|_| false)
            }
        };
        result.unwrap_or_else(|e| {
            crate::log!("reading ahead failed: {e}");
            *early = None;
            true
        })
    }

    /// Whether `cut` returns at once. Starts to read back if that didn't happen yet.
    fn is_ready(&self, rect: RECT) -> bool {
        let (order, mut early) = (self.order(rect), self.early.borrow_mut());
        if let Some(c) = early.as_mut().filter(|c| c.order == order) {
            return order.direct && c.is_ready(&self.gpu, self.frames()).unwrap_or(false);
        }
        *early = None;
        *early = Cut::start(&self.gpu, self.frames(), order).ok();
        false
    }

    /// Calls `read_ahead` once the mouse rests.
    fn expect_rest(&self, v: &View) {
        unsafe { SetTimer(Some(v.hwnd.get()), TIMER_REST, 30, None) };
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
                st.selection = intersect(rect, self.view(m).rect);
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
            _ => {
                let ready = self.is_ready(rect);
                self.close(ready, |o| o.cut(rect));
            }
        }
    }

    /// The area of a free-form selection.
    fn around(&self, path: &[POINT]) -> Option<RECT> {
        let r = RECT {
            left: path.iter().map(|p| p.x).min()?,
            top: path.iter().map(|p| p.y).min()?,
            right: path.iter().map(|p| p.x).max()? + 1,
            bottom: path.iter().map(|p| p.y).max()? + 1,
        };
        intersect(r, self.bounds())
    }

    fn accept_freeform(self: &Rc<Self>, path: Vec<POINT>) {
        let Some(r) = self.around(&path) else { return };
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
        self.views.borrow().iter().position(|v| contains(v.rect, p)).unwrap_or(0)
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
                monitor: self.view(st.host).monitor.clone(),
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
            let f = self.frames().get(i)?;
            cache[i] = f.read_sdr(&self.gpu, 0, 0, f.monitor.width(), f.monitor.height()).ok().map(Rc::new);
        }
        cache[i].clone()
    }

    fn pixel_at(&self, p: POINT) -> Option<[u8; 3]> {
        let i = self.monitor_at(p);
        let r = self.view(i).rect;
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
                            self.view(st.host).rect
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
                self.expect_rest(v);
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
            let host = self.view(st.host).rect;
            let limit = if st.mode == Mode::Record { host } else { b };
            match st.grab {
                Grab::New(start) => {
                    let area = if st.mode == Mode::Record { self.view(self.monitor_at(start)).rect } else { b };
                    st.selection = selection(start, p, area, win::key_down(VK_SHIFT));
                    if st.shape == Shape::Free && st.path.last().is_none_or(|l| *l != p) {
                        st.path.push(p);
                    }
                    self.expect_rest(v);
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

    /// Brings all windows up to date and shows them together.
    fn paint_all(&self) -> Result<()> {
        // Waits until the compositor has taken the previous picture. Input that arrives meanwhile
        // is merged into the next one, so fast mice don't cause frames nobody sees.
        let _ = unsafe { self.gpu.dcomp.WaitForCommitCompletion() };
        for v in self.views.borrow().iter() {
            let _ = unsafe { ValidateRect(Some(v.hwnd.get()), None) };
        }
        self.paint_views()
    }

    fn paint_views(&self) -> Result<()> {
        self.arrange_views()?;
        let views = self.views.borrow().clone();
        for v in &views {
            let Some(layers) = v.layers.get() else { continue };
            let st = &mut *self.st.borrow_mut();
            layers.detail(&self.gpu, &self.painter, |c| self.paint_detail(v, c, st))?;
            if v.index.get() != st.host {
                layers.hide_bar()?;
                continue;
            }
            st.ui.begin();
            if st.grab == Grab::None || st.grab == Grab::Markup {
                layers.bar(&self.gpu, &self.painter, |c| self.paint_toolbar(v, c, st))?;
            } else {
                layers.hide_bar()?;
            }
        }
        unsafe { self.gpu.dcomp.Commit() }
    }

    fn arrange_views(&self) -> Result<()> {
        let st = self.st.borrow();
        for v in self.views.borrow().iter() {
            if let Some(layers) = v.layers.get() {
                layers.arrange(scene(v, &st))?;
            }
        }
        Ok(())
    }

    /// Everything about the selection that isn't a plain rectangle.
    fn paint_detail(&self, v: &View, c: &Canvas, st: &State) {
        if st.mode == Mode::Color {
            return self.paint_magnifier(v, c, st);
        }
        if st.drawing_path() {
            if st.path.len() > 2 {
                let _ = self.paint_freeform(v, c, &st.path);
            }
            return;
        }
        let Some(sel) = st.hole() else { return };
        let r = v.local(sel);
        let r = rect(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
        c.pixels(0.0, 0.0);
        if let Some(a) = &st.markup {
            c.clip(r, || a.draw(c, Matrix3x2::translation(r.x, r.y), true));
            c.pixels(0.0, 0.0);
        }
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

    /// The layers darken everything around the bounds of the path. This does the rest inside.
    fn paint_freeform(&self, v: &View, c: &Canvas, path: &[POINT]) -> Result<()> {
        let r = v.local(path_bounds(path));
        unsafe {
            let shape = |around: bool| -> Result<ID2D1PathGeometry1> {
                let g = c.gpu.d2d_factory.CreatePathGeometry()?;
                let sink = g.Open()?;
                let figure = |points: &mut dyn Iterator<Item = (i32, i32)>| {
                    let mut points = points.map(|(x, y)| vec2(x as f32, y as f32));
                    if let Some(first) = points.next() {
                        sink.BeginFigure(first, D2D1_FIGURE_BEGIN_FILLED);
                        points.for_each(|p| sink.AddLine(p));
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    }
                };
                // Turns the inside of the path into the outside.
                if around {
                    figure(&mut [(r.left, r.top), (r.right, r.top), (r.right, r.bottom), (r.left, r.bottom)].into_iter());
                }
                figure(&mut path.iter().map(|p| (p.x - v.rect.left, p.y - v.rect.top)));
                sink.Close()?;
                Ok(g)
            };
            c.pixels(0.0, 0.0);
            c.dc.FillGeometry(&shape(true)?, c.brush(layers::dim_color(v.monitor.hdr)), None);
            c.dc.DrawGeometry(&shape(false)?, c.brush(rgb(0xffffff)), 1.5 * c.scale, c.round);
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

impl State {
    fn drawing_path(&self) -> bool {
        self.shape == Shape::Free && self.mode == Mode::Snip && self.phase == Phase::Select
    }

    /// The part of the desktop that stays bright.
    fn hole(&self) -> Option<RECT> {
        self.selection.or(self.hover)
    }
}

/// What the plain layers of a window show.
fn scene(v: &View, st: &State) -> Scene {
    // Recording shows the live desktop underneath, everything else the frozen picture.
    let frozen = st.mode != Mode::Record;
    if st.mode == Mode::Color {
        return Scene { frozen, ..Default::default() };
    }
    if st.drawing_path() {
        let hole = (st.path.len() > 2).then(|| v.local(path_bounds(&st.path)));
        return Scene { frozen, dim: true, hole, frame: 0 };
    }
    let frame = (1.5 * v.scale).round().max(1.0) as i32;
    Scene { frozen, dim: true, hole: st.hole().map(|r| v.local(r)), frame }
}

/// The monitor that carries the toolbar.
fn host(views: &[Rc<View>], mouse: POINT) -> usize {
    let at = |test: &dyn Fn(&View) -> bool| views.iter().position(|v| test(v));
    at(&|v| contains(v.rect, mouse)).or_else(|| at(&|v| v.monitor.primary)).unwrap_or(0)
}

fn path_bounds(path: &[POINT]) -> RECT {
    let (x, y) = (path.iter().map(|p| p.x), path.iter().map(|p| p.y));
    RECT {
        left: x.clone().min().unwrap_or(0),
        top: y.clone().min().unwrap_or(0),
        right: x.max().unwrap_or(0),
        bottom: y.max().unwrap_or(0),
    }
}

impl View {
    /// In pixels of the window.
    fn local(&self, r: RECT) -> RECT {
        let (x, y) = (self.rect.left, self.rect.top);
        RECT { left: r.left - x, top: r.top - y, right: r.right - x, bottom: r.bottom - y }
    }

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
            WM_TIMER if wp.0 == TIMER_REST => {
                let done = o.read_ahead();
                // Asks often, because the first answer of the driver is always no.
                unsafe {
                    if done {
                        let _ = KillTimer(Some(hwnd), TIMER_REST);
                    } else {
                        SetTimer(Some(hwnd), TIMER_REST, 10, None);
                    }
                }
            }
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

/// The picture of a finished selection. `early` may have started already.
pub fn cut(gpu: &Gpu, frames: &[Frame], order: Order, early: Option<Cut>) -> Result<Outcome> {
    let start = |order| early.map_or_else(|| Cut::start(gpu, frames, order), Ok);
    let finish = |c: Cut| match order.direct {
        true => c.shot(gpu, frames).map(Outcome::Shot),
        false => c.image(gpu, frames).map(Outcome::Image),
    };
    start(order).and_then(finish).or_else(|e| {
        crate::log!("cut failed, trying the simple way: {e}");
        capture::cut(gpu, frames, order.rect, order.keep).map(Outcome::Image)
    })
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
pub fn mask_polygon(img: &mut Image, path: &[(i32, i32)]) {
    const S: usize = 4;
    let w = img.width as usize;
    rows(&mut img.data, w * 4, |y, row| {
        let mut coverage = vec![0u16; w];
        let mut xs: Vec<f32> = Vec::new();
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
            xs.sort_unstable_by(f32::total_cmp);
            for span in xs.chunks_exact(2) {
                let s = (span[0] * S as f32).round().max(0.0) as usize;
                let e = ((span[1] * S as f32).round() as usize).min(w * S);
                if e <= s {
                    continue;
                }
                let (first, last) = (s / S, (e - 1) / S);
                if first == last {
                    coverage[first] += (e - s) as u16;
                    continue;
                }
                coverage[first] += ((first + 1) * S - s) as u16;
                coverage[first + 1..last].iter_mut().for_each(|c| *c += S as u16);
                coverage[last] += (e - last * S) as u16;
            }
        }
        for (p, c) in row.as_chunks_mut::<4>().0.iter_mut().zip(coverage) {
            p[3] = (c as u32 * 255 / (S * S) as u32) as u8;
            if p[3] == 0 {
                *p = [0; 4];
            }
        }
    });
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

    /// Two made-up monitors with different scaling, side by side.
    fn fake_monitors() -> Vec<capture::Monitor> {
        let real = capture::monitors().unwrap();
        [(RECT { left: 0, top: 0, right: 1600, bottom: 900 }, 120, true), (RECT { left: 1600, top: -100, right: 2400, bottom: 1000 }, 96, false)]
            .map(|(rect, dpi, primary)| {
                let mut m = real[0].clone();
                (m.rect, m.dpi, m.primary, m.hdr, m.white) = (rect, dpi, primary, false, 1.0);
                m
            })
            .to_vec()
    }

    fn fake_frame(gpu: &Gpu, m: &capture::Monitor) -> Frame {
        use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM};
        let (w, h) = (m.width(), m.height());
        let data: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x * 255 / w) as u8, (y * 255 / h) as u8, ((x / 40 + y / 40) % 2 * 160 + 40) as u8, 255]))
            .collect();
        let tex = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).unwrap();
        unsafe { gpu.ctx.UpdateSubresource(&tex, 0, None, data.as_ptr().cast(), w * 4, 0) };
        let view = crate::gpu::srv(&gpu.d3d, &tex).unwrap();
        Frame { monitor: m.clone(), tex, view, float: false }
    }

    /// Opens the selection where the user doesn't see it.
    fn setup() -> Rc<Gpu> {
        use windows::Win32::System::Com::*;
        use windows::Win32::UI::HiDpi::*;
        crate::clip::tests::leave_desktop();
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        Rc::new(Gpu::new().unwrap())
    }

    /// The mouse, failed monitors and small selections.
    #[test]
    #[ignore = "needs a process of its own: cargo test edges -- --ignored"]
    fn edges() {
        let gpu = setup();
        let real = capture::monitors().unwrap();
        let style = |h| WINDOW_EX_STYLE(unsafe { GetWindowLongW(h, GWL_EXSTYLE) } as u32);
        let open = |keep: &dyn Fn(usize) -> bool, shape| {
            let freeze = |list: &[Monitor]| {
                // Visible, but the mouse and the list of windows don't see them. Windows doesn't
                // tell that on this desktop, only the styles can be checked.
                let mut last = None;
                for _ in list {
                    let h = unsafe { FindWindowExW(None, last, win::CLASS, None) }.unwrap();
                    assert!(WINDOW_STYLE(unsafe { GetWindowLongW(h, GWL_STYLE) } as u32).contains(WS_VISIBLE));
                    assert!(style(h).contains(GHOST | STYLE));
                    last = Some(h);
                }
                let frames: Vec<_> = list.iter().enumerate().map(|(i, m)| keep(i).then(|| any_frame(&gpu, m))).collect();
                if frames.iter().all(Option::is_none) { Err(E_FAIL.into()) } else { Ok(frames) }
            };
            Overlay::open(&gpu, real.clone(), &Settings::default(), Mode::Snip, shape, Keep::File, true, freeze, Box::new(|_| ()))
        };
        let ours = || unsafe { FindWindowExW(None, None, win::CLASS, None) }.is_ok();

        for shape in [Shape::Rect, Shape::Window, Shape::Free] {
            let o = open(&|_| true, shape).unwrap();
            assert_eq!(o.views.borrow().len(), real.len());
            for v in o.views.borrow().iter() {
                let h = v.hwnd.get();
                assert!(!style(h).contains(GHOST) && style(h).contains(STYLE));
            }
            o.cancel();
            assert!(!ours());
        }
        // Each monitor failing on its own, then all of them.
        for lost in 0..real.len().min(2) {
            if real.len() < 2 {
                break;
            }
            let o = open(&|i| i != lost, Shape::Rect).unwrap();
            assert_eq!(o.views.borrow().len(), real.len() - 1);
            assert_eq!(o.frames().len(), real.len() - 1);
            let v = o.view(0);
            assert_ne!(v.rect, real[lost].rect);
            assert_eq!(o.frames()[0].monitor.rect, v.rect);
            drag(&o);
            o.cancel();
            assert!(!ours());
        }
        assert!(open(&|_| false, Shape::Rect).is_err());
        assert!(!ours());

        let o = open(&|_| true, Shape::Rect).unwrap();
        let (v, r) = (o.view(0), real[0].rect);
        for (w, h) in [(1, 1), (1, 300), (300, 1), (0, 0), (r.right - r.left, r.bottom - r.top)] {
            o.st.borrow_mut().selection = Some(RECT { left: r.left, top: r.top, right: r.left + w, bottom: r.top + h });
            o.st.borrow_mut().phase = Phase::Adjust;
            o.paint_all().unwrap();
        }
        o.st.borrow_mut().phase = Phase::Select;
        o.st.borrow_mut().shape = Shape::Free;
        for path in [vec![], vec![POINT { x: 5, y: 5 }], vec![POINT { x: 5, y: 5 }; 9], (0..9).map(|x| POINT { x, y: 7 }).collect()] {
            o.st.borrow_mut().path = path;
            o.paint_all().unwrap();
        }
        drop(v);
        o.cancel();
        o.cancel();
    }

    /// The way from the mouse to the picture, with and without a rest before the button is
    /// released.
    #[test]
    #[ignore = "needs a process of its own: cargo test results_match -- --ignored"]
    fn results_match_a_plain_cut() {
        let gpu = setup();
        let p = |x, y| POINT { x, y };
        for (shape, keep, direct) in [
            (Shape::Rect, Keep::File, true),
            (Shape::Rect, Keep::File, false),
            (Shape::Rect, Keep::Colours, false),
            (Shape::Window, Keep::File, true),
            (Shape::Free, Keep::File, true),
        ] {
            for rest in [None, Some(false), Some(true)] {
                let result = Rc::new(RefCell::new(None));
                let done = { let r = result.clone(); Box::new(move |outcome| *r.borrow_mut() = Some(outcome)) };
                let freeze = |m: &[Monitor]| Ok(m.iter().map(|m| Some(fake_frame(&gpu, m))).collect());
                let o = Overlay::open(&gpu, fake_monitors(), &Settings::default(), Mode::Snip, shape, keep, direct, freeze, done).unwrap();
                let v = o.view(0);
                // The toolbar is at the top.
                let window = RECT { left: 300, top: 300, right: 1700, bottom: 800 };
                o.st.borrow_mut().hover = Some(window);
                let wait = || for i in 0.. {
                    if o.read_ahead() { break }
                    assert!(i < 1000);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                };
                let mut rect = window;
                if shape == Shape::Window {
                    if rest.is_some() { wait() }
                    o.st.borrow_mut().hover = Some(window);
                } else {
                    o.mouse_down(&v, p(300, 400));
                    for to in [p(900, 640), p(1200, 500), p(1700, 800)] {
                        o.mouse_move(&v, to);
                    }
                    if rest.is_some() { wait() }
                    // Moves on after the rest, so what was read is of no use.
                    if rest == Some(false) { o.mouse_move(&v, p(1650, 760)) }
                    let end = if rest == Some(false) { p(1650, 760) } else { p(1700, 800) };
                    rect = RECT { left: 300, top: 400, right: end.x + 1, bottom: end.y.max(800 * (shape == Shape::Free) as i32) + 1 };
                    if shape == Shape::Free { rect.right = 1701 }
                }
                assert_eq!(o.early.borrow().is_some(), rest.is_some());
                o.mouse_up(&v, if shape == Shape::Window { p(700, 600) } else { p(rect.right - 1, rect.bottom - 1) });
                let want = capture::cut(&gpu, o.frames(), rect, Keep::Nothing).unwrap();
                let name = format!("{shape:?} {rest:?}");
                match result.take().expect("a result") {
                    Outcome::Shot(s) => {
                        use crate::image::Picture;
                        assert!(direct && shape != Shape::Free, "{name}");
                        assert_eq!(s.size(), want.size(), "{name}");
                        assert!((0..want.height as usize).all(|y| *s.row(y) == want.data[y * want.stride()..][..want.stride()]), "{name}");
                    }
                    Outcome::Image(i) => {
                        assert_eq!((i.width, i.height), want.size(), "{name}");
                        if shape == Shape::Free {
                            assert!(!i.is_opaque());
                        } else {
                            assert!(!direct && i.data == want.data, "{name}");
                        }
                    }
                    _ => panic!("no picture for {name}"),
                }
            }
        }
    }

    /// Black, in the format that the capture of this monitor has.
    fn any_frame(gpu: &Gpu, m: &Monitor) -> Frame {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let format = if m.hdr { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        let tex = layers::picture_texture(gpu, m.width(), m.height(), format).unwrap();
        let view = crate::gpu::srv(&gpu.d3d, &tex).unwrap();
        Frame { monitor: m.clone(), tex, view, float: m.hdr }
    }

    /// Moves the mouse with a selection and draws, as the window procedure does.
    fn drag(o: &Rc<Overlay>) {
        let v = o.view(0);
        o.mouse_down(&v, POINT { x: 100, y: 200 });
        for i in 0..6 {
            o.mouse_move(&v, POINT { x: 3000 - i * 7, y: 1500 + i * 5 });
            o.paint_all().unwrap();
        }
        o.st.borrow_mut().grab = Grab::None;
        o.st.borrow_mut().selection = None;
        o.paint_all().unwrap();
    }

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
