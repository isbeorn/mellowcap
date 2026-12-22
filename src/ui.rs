//! Drawing surface and a small immediate-mode widget set in the Windows 11 style.

use crate::gpu::Gpu;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;
use windows_numerics::{Matrix3x2, Vector2};

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub const fn rgb(hex: u32) -> Color {
    Color {
        r: ((hex >> 16) & 255) as f32 / 255.0,
        g: ((hex >> 8) & 255) as f32 / 255.0,
        b: (hex & 255) as f32 / 255.0,
        a: 1.0,
    }
}

impl Color {
    pub const fn alpha(self, a: f32) -> Color {
        Color { a, ..self }
    }
    pub fn hex(self) -> u32 {
        let c = |v: f32| (v * 255.0).round() as u32;
        c(self.r) << 16 | c(self.g) << 8 | c(self.b)
    }
}

/// Rectangle in device independent pixels.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub const fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn inset(&self, d: f32) -> Rect {
        rect(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    pub fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.right(), bottom: self.bottom() }
    }
}

pub fn vec2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    pub panel: Color,
    pub border: Color,
    pub text: Color,
    pub text2: Color,
    pub hover: Color,
    pub pressed: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub control: Color,
}

impl Theme {
    pub fn new(dark: bool) -> Theme {
        let kind = if dark { UIColorType::AccentLight2 } else { UIColorType::AccentDark1 };
        let accent = UISettings::new()
            .and_then(|s| s.GetColorValue(kind))
            .map(|c| rgb((c.R as u32) << 16 | (c.G as u32) << 8 | c.B as u32))
            .unwrap_or(rgb(if dark { 0x60cdff } else { 0x005fb8 }));
        if dark {
            Theme {
                dark,
                panel: rgb(0x2c2c2c),
                border: rgb(0x454545),
                text: rgb(0xffffff),
                text2: rgb(0xc5c5c5),
                hover: rgb(0xffffff).alpha(0.08),
                pressed: rgb(0xffffff).alpha(0.04),
                accent,
                on_accent: rgb(0x000000),
                control: rgb(0xffffff).alpha(0.06),
            }
        } else {
            Theme {
                dark,
                panel: rgb(0xfcfcfc),
                border: rgb(0xd5d5d5),
                text: rgb(0x1b1b1b),
                text2: rgb(0x5d5d5d),
                hover: rgb(0x000000).alpha(0.05),
                pressed: rgb(0x000000).alpha(0.03),
                accent,
                on_accent: rgb(0xffffff),
                control: rgb(0xffffff).alpha(0.7),
            }
        }
    }
}

/// Drawing surface of a window. It is a composition surface instead of a swap chain because
/// drivers may block the first present of each window for several screen refreshes.
pub struct Surface {
    pub gpu: Rc<Gpu>,
    pub dc: ID2D1DeviceContext,
    content: RefCell<IDCompositionSurface>,
    visual: IDCompositionVisual,
    _target: IDCompositionTarget,
    format: DXGI_FORMAT,
    /// scRGB value of SDR white when the surface is HDR.
    white: Option<f32>,
    size: Cell<(u32, u32)>,
    brush: ID2D1SolidColorBrush,
    round: ID2D1StrokeStyle,
    formats: RefCell<HashMap<(u32, bool, bool), IDWriteTextFormat>>,
}

impl Surface {
    /// `white` selects a floating point surface that can show frozen HDR content unchanged.
    pub fn new(gpu: &Rc<Gpu>, hwnd: HWND, w: u32, h: u32, white: Option<f32>) -> Result<Surface> {
        unsafe {
            let format = if white.is_some() { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            let content = gpu.dcomp.CreateSurface(w, h, format, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
            let target = gpu.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = gpu.dcomp.CreateVisual()?;
            visual.SetContent(&content)?;
            target.SetRoot(&visual)?;
            let dc = gpu.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
            let round = round_stroke(gpu)?;
            Ok(Surface {
                gpu: gpu.clone(),
                dc,
                content: RefCell::new(content),
                visual,
                _target: target,
                format,
                white,
                size: Cell::new((w, h)),
                brush,
                round,
                formats: Default::default(),
            })
        }
    }

    pub fn resize(&self, w: u32, h: u32) -> Result<()> {
        if self.size.get() != (w, h) && w > 0 && h > 0 {
            unsafe {
                let content = self.gpu.dcomp.CreateSurface(w, h, self.format, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
                self.visual.SetContent(&content)?;
                *self.content.borrow_mut() = content;
            }
            self.size.set((w, h));
        }
        Ok(())
    }

    /// Waits until the compositor has taken the previous picture. Input that arrives meanwhile
    /// is merged into the next one, so fast mice don't cause frames nobody sees.
    pub fn pace(&self) {
        let _ = unsafe { self.gpu.dcomp.WaitForCommitCompletion() };
    }

    pub fn paint(&self, scale: f32, draw: impl FnOnce(&Canvas)) -> Result<()> {
        self.render(scale, draw)?;
        self.commit()
    }

    /// Shows everything rendered since the last call, in all windows at once. A second commit
    /// within the same refresh blocks, so windows that change together should share one.
    pub fn commit(&self) -> Result<()> {
        unsafe { self.gpu.dcomp.Commit() }
    }

    /// Runs `draw` with a canvas whose unit is `scale` physical pixels.
    pub fn render(&self, scale: f32, draw: impl FnOnce(&Canvas)) -> Result<()> {
        unsafe {
            let content = self.content.borrow();
            let mut offset = POINT::default();
            let back: IDXGISurface = content.BeginDraw(None, &mut offset)?;
            let result = self.draw(&back, offset, scale, draw);
            content.EndDraw()?;
            result
        }
    }

    unsafe fn draw(&self, back: &IDXGISurface, offset: POINT, scale: f32, draw: impl FnOnce(&Canvas)) -> Result<()> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: self.format, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        unsafe {
            let bitmap = self.dc.CreateBitmapFromDxgiSurface(back, Some(&props))?;
            self.dc.SetTarget(&bitmap);
            self.dc.BeginDraw();
            let canvas = Canvas {
                gpu: &self.gpu,
                dc: &self.dc,
                brush: &self.brush,
                round: &self.round,
                formats: &self.formats,
                white: self.white,
                scale,
                origin: (offset.x as f32, offset.y as f32),
            };
            // The surface may be a part of a larger texture.
            let (w, h) = self.size.get();
            canvas.pixels(0.0, 0.0);
            canvas.clip(rect(0.0, 0.0, w as f32, h as f32), || {
                self.dc.Clear(None);
                canvas.dip();
                draw(&canvas);
            });
            let result = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            result
        }
    }
}

pub fn round_stroke(gpu: &Gpu) -> Result<ID2D1StrokeStyle> {
    let props = D2D1_STROKE_STYLE_PROPERTIES1 {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 10.0,
        ..Default::default()
    };
    unsafe { gpu.d2d_factory.CreateStrokeStyle(&props, None)?.cast() }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy)]
pub struct Font {
    pub size: f32,
    pub bold: bool,
}

pub const BODY: Font = Font { size: 14.0, bold: false };
pub const STRONG: Font = Font { size: 14.0, bold: true };
pub const CAPTION: Font = Font { size: 12.0, bold: false };

pub struct Canvas<'a> {
    pub gpu: &'a Gpu,
    pub dc: &'a ID2D1DeviceContext,
    pub brush: &'a ID2D1SolidColorBrush,
    pub round: &'a ID2D1StrokeStyle,
    pub formats: &'a RefCell<HashMap<(u32, bool, bool), IDWriteTextFormat>>,
    pub white: Option<f32>,
    pub scale: f32,
    /// Where the picture starts in the target.
    pub origin: (f32, f32),
}

pub fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

impl Canvas<'_> {
    /// Colour in the space of the target.
    pub fn color(&self, c: Color) -> D2D1_COLOR_F {
        match self.white {
            None => D2D1_COLOR_F { r: c.r, g: c.g, b: c.b, a: c.a },
            Some(w) => D2D1_COLOR_F {
                r: srgb_to_linear(c.r) * w,
                g: srgb_to_linear(c.g) * w,
                b: srgb_to_linear(c.b) * w,
                a: c.a,
            },
        }
    }

    pub fn brush(&self, c: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&self.color(c)) };
        self.brush
    }

    /// Units are device independent pixels.
    pub fn dip(&self) {
        self.transform(&Matrix3x2::scale(self.scale, self.scale));
    }

    /// Units are physical pixels, shifted by (x, y).
    pub fn pixels(&self, x: f32, y: f32) {
        self.transform(&Matrix3x2::translation(x, y));
    }

    pub fn transform(&self, m: &Matrix3x2) {
        let m = Matrix3x2 { M31: m.M31 + self.origin.0, M32: m.M32 + self.origin.1, ..*m };
        unsafe { self.dc.SetTransform(&m) };
    }

    pub fn fill(&self, r: Rect, c: Color) {
        unsafe { self.dc.FillRectangle(&r.d2d(), self.brush(c)) };
    }

    pub fn stroke(&self, r: Rect, c: Color, width: f32) {
        unsafe { self.dc.DrawRectangle(&r.d2d(), self.brush(c), width, None) };
    }

    pub fn fill_round(&self, r: Rect, radius: f32, c: Color) {
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.dc.FillRoundedRectangle(&rr, self.brush(c)) };
    }

    pub fn stroke_round(&self, r: Rect, radius: f32, c: Color, width: f32) {
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.dc.DrawRoundedRectangle(&rr, self.brush(c), width, None) };
    }

    pub fn ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color) {
        let e = D2D1_ELLIPSE { point: vec2(cx, cy), radiusX: rx, radiusY: ry };
        unsafe { self.dc.FillEllipse(&e, self.brush(c)) };
    }

    pub fn ring(&self, cx: f32, cy: f32, r: f32, c: Color, width: f32) {
        let e = D2D1_ELLIPSE { point: vec2(cx, cy), radiusX: r, radiusY: r };
        unsafe { self.dc.DrawEllipse(&e, self.brush(c), width, None) };
    }

    pub fn line(&self, a: (f32, f32), b: (f32, f32), c: Color, width: f32) {
        unsafe { self.dc.DrawLine(vec2(a.0, a.1), vec2(b.0, b.1), self.brush(c), width, self.round) };
    }

    pub fn clip(&self, r: Rect, draw: impl FnOnce()) {
        unsafe {
            self.dc.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
            draw();
            self.dc.PopAxisAlignedClip();
        }
    }

    fn format(&self, font: Font, icon: bool) -> IDWriteTextFormat {
        let key = ((font.size * 16.0) as u32, font.bold, icon);
        self.formats
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| text_format(self.gpu, font, icon).expect("text format"))
            .clone()
    }

    pub fn layout(&self, text: &str, font: Font, w: f32, align: Align) -> IDWriteTextLayout {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout =
                self.gpu.dwrite.CreateTextLayout(&utf16, &self.format(font, false), w, 10000.0).expect("text layout");
            let _ = layout.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            layout
        }
    }

    pub fn measure(&self, text: &str, font: Font, w: f32) -> (f32, f32) {
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = unsafe { self.layout(text, font, w, Align::Left).GetMetrics(&mut m) };
        (m.width.ceil(), m.height)
    }

    /// Draws text vertically centred in `r`, wrapping at its width.
    pub fn text(&self, text: &str, r: Rect, font: Font, c: Color, align: Align) {
        let layout = self.layout(text, font, r.w, align);
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = layout.GetMetrics(&mut m);
            let origin = vec2(r.x, r.y + (r.h - m.height) / 2.0);
            self.dc.DrawTextLayout(origin, &layout, self.brush(c), D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
    }

    /// Draws a Segoe Fluent Icons glyph centred in `r`.
    pub fn icon(&self, glyph: char, r: Rect, size: f32, c: Color) {
        if glyph == icon::SHAPES {
            return self.shapes_icon(r, size, c);
        }
        let mut buf = [0u16; 2];
        let text = glyph.encode_utf16(&mut buf);
        let format = self.format(Font { size, bold: false }, true);
        let side = size * 2.0;
        let (cx, cy) = r.center();
        let area = rect(cx - side / 2.0, cy - side / 2.0, side, side);
        unsafe {
            self.dc.DrawText(
                text,
                &format,
                &area.d2d(),
                self.brush(c),
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        };
    }

    /// A square behind a circle. The icon font has no such glyph.
    fn shapes_icon(&self, r: Rect, size: f32, c: Color) {
        let (cx, cy) = r.center();
        let (l, t, u) = (cx - size / 2.0, cy - size / 2.0, size / 16.0);
        let circle = (l + 10.5 * u, t + 10.5 * u);
        self.ring(circle.0, circle.1, 4.75 * u, c, u);
        let (a, b, k) = (0.75 * u, 10.0 * u, 1.5 * u);
        let line = |p: (f32, f32), q: (f32, f32)| self.line((l + p.0, t + p.1), (l + q.0, t + q.1), c, u);
        line((a + k, a), (b - k, a));
        line((a, a + k), (a, b - k));
        line((a + k, a), (a, a + k));
        line((b - k, a), (b, a + k));
        line((a, b - k), (a + k, b));
        line((b, a + k), (b, 4.0 * u));
        line((a + k, b), (4.0 * u, b));
    }

    /// Floating panel with border and a soft shadow.
    pub fn panel(&self, r: Rect, radius: f32, theme: &Theme) {
        for i in 1..=6 {
            let d = i as f32;
            let shadow = rect(r.x - d, r.y - d + 2.0, r.w + 2.0 * d, r.h + 2.0 * d);
            self.fill_round(shadow, radius + d, rgb(0).alpha(0.035));
        }
        self.fill_round(r, radius, theme.panel);
        self.stroke_round(rect(r.x + 0.5, r.y + 0.5, r.w - 1.0, r.h - 1.0), radius, theme.border, 1.0);
    }
}

fn text_format(gpu: &Gpu, font: Font, icon: bool) -> Result<IDWriteTextFormat> {
    let family = if icon { w!("Segoe Fluent Icons") } else { w!("Segoe UI Variable Text") };
    let weight = if font.bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
    unsafe {
        let f = gpu.dwrite.CreateTextFormat(
            family,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            font.size,
            w!(""),
        )?;
        if icon {
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        Ok(f)
    }
}

/// Glyphs from Segoe Fluent Icons.
pub mod icon {
    pub const CAMERA: char = '\u{e722}';
    pub const VIDEO: char = '\u{e714}';
    pub const RECTANGLE: char = '\u{f407}';
    pub const FREEFORM: char = '\u{f408}';
    pub const WINDOW: char = '\u{f7ed}';
    pub const FULLSCREEN: char = '\u{e7f4}';
    pub const CHEVRON: char = '\u{e70d}';
    pub const CLOSE: char = '\u{e711}';
    pub const ADD: char = '\u{e710}';
    pub const UNDO: char = '\u{e7a7}';
    pub const REDO: char = '\u{e7a6}';
    pub const SAVE: char = '\u{e74e}';
    pub const COPY: char = '\u{e8c8}';
    pub const SHARE: char = '\u{e72d}';
    pub const MORE: char = '\u{e712}';
    pub const PEN: char = '\u{ed63}';
    pub const HIGHLIGHTER: char = '\u{e7e6}';
    pub const ERASER: char = '\u{e75c}';
    pub const CROP: char = '\u{e7a8}';
    pub const EYEDROPPER: char = '\u{ef3c}';
    pub const TIMER: char = '\u{e916}';
    pub const ZOOM: char = '\u{e71e}';
    pub const PRINT: char = '\u{e749}';
    pub const OPEN: char = '\u{e8e5}';
    pub const SETTINGS: char = '\u{e713}';
    pub const FOLDER: char = '\u{e8b7}';
    pub const MIC: char = '\u{e720}';
    pub const MIC_OFF: char = '\u{ec54}';
    pub const VOLUME: char = '\u{e767}';
    pub const MUTE: char = '\u{e74f}';
    pub const PLAY: char = '\u{e768}';
    pub const PAUSE: char = '\u{e769}';
    pub const DELETE: char = '\u{e74d}';
    /// Drawn by `Canvas::shapes_icon`.
    pub const SHAPES: char = '\u{1}';
    pub const TEXT: char = '\u{e8d2}';
    pub const OCR: char = '\u{e8e9}';
    pub const BLUR: char = '\u{e727}';
    pub const ROTATE: char = '\u{e7ad}';
    pub const MARKUP: char = '\u{e70f}';
    pub const PAINT: char = '\u{e790}';
    pub const BACK: char = '\u{e72b}';
    pub const TRIM: char = '\u{e8c6}';
}

#[derive(Clone)]
struct Item {
    id: u32,
    rect: Rect,
    tip: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Look {
    /// Transparent until hovered.
    #[default]
    Subtle,
    /// Subtle with a selected background.
    Checked,
    /// Filled with the accent colour.
    Accent,
    /// Outlined control background.
    Standard,
    Disabled,
}

/// Interaction state. Widgets are declared while painting and hit-tested against that list.
#[derive(Default)]
pub struct Ui {
    items: Vec<Item>,
    pub hover: Option<u32>,
    pub pressed: Option<u32>,
    pub focus: Option<u32>,
    tip_visible: bool,
}

impl Ui {
    pub fn begin(&mut self) {
        self.items.clear();
    }

    fn add(&mut self, id: u32, r: Rect, tip: &str) {
        self.items.push(Item { id, rect: r, tip: tip.into() });
    }

    /// Registers an area that swallows the mouse without being a control.
    pub fn block(&mut self, r: Rect) {
        self.add(0, r, "");
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<u32> {
        self.items.iter().rev().find(|i| i.rect.contains(x, y)).map(|i| i.id)
    }

    pub fn rect_of(&self, id: u32) -> Option<Rect> {
        self.items.iter().rev().find(|i| i.id == id).map(|i| i.rect)
    }

    /// Returns true if a repaint is needed.
    pub fn mouse_move(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit(x, y).filter(|&i| i != 0);
        let changed = hit != self.hover;
        if changed {
            self.hover = hit;
            self.tip_visible = false;
        }
        changed
    }

    pub fn mouse_leave(&mut self) -> bool {
        self.tip_visible = false;
        self.hover.take().is_some()
    }

    /// Returns true if the mouse is over a widget or blocked area.
    pub fn mouse_down(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit(x, y);
        self.pressed = hit.filter(|&i| i != 0);
        self.tip_visible = false;
        self.focus = None;
        hit.is_some()
    }

    /// Returns the clicked widget.
    pub fn mouse_up(&mut self, x: f32, y: f32) -> Option<u32> {
        let pressed = self.pressed.take()?;
        (self.hit(x, y) == Some(pressed)).then_some(pressed)
    }

    pub fn show_tip(&mut self) -> bool {
        let show = self.hover.is_some() && !self.tip_visible;
        self.tip_visible |= show;
        show
    }

    /// Moves keyboard focus between widgets.
    pub fn tab(&mut self, back: bool) {
        let ids: Vec<u32> = self.items.iter().map(|i| i.id).filter(|&i| i != 0).collect();
        if ids.is_empty() {
            return;
        }
        let pos = self.focus.and_then(|f| ids.iter().position(|&i| i == f));
        let n = ids.len();
        self.focus = Some(ids[match (pos, back) {
            (None, false) => 0,
            (None, true) => n - 1,
            (Some(p), false) => (p + 1) % n,
            (Some(p), true) => (p + n - 1) % n,
        }]);
    }

    /// Declares a control and paints its background. Returns the foreground colour.
    pub fn control(&mut self, c: &Canvas, t: &Theme, id: u32, r: Rect, look: Look, tip: &str) -> Color {
        if look == Look::Disabled {
            return t.text.alpha(0.36);
        }
        self.add(id, r, tip);
        let hovered = self.hover == Some(id);
        let pressed = self.pressed == Some(id);
        let state = match (hovered, pressed) {
            (_, true) => Some(t.pressed),
            (true, _) => Some(t.hover),
            _ => None,
        };
        let mut fg = t.text;
        match look {
            Look::Accent => {
                let a = if pressed { 0.8 } else if hovered { 0.9 } else { 1.0 };
                c.fill_round(r, 4.0, t.accent.alpha(a));
                fg = t.on_accent;
            }
            Look::Checked => {
                c.fill_round(r, 4.0, t.hover);
                if let Some(s) = state {
                    c.fill_round(r, 4.0, s);
                }
                let (cx, _) = r.center();
                c.fill_round(rect(cx - 8.0, r.bottom() - 3.0, 16.0, 3.0), 1.5, t.accent);
            }
            Look::Standard => {
                c.fill_round(r, 4.0, state.unwrap_or(t.control));
                c.stroke_round(rect(r.x + 0.5, r.y + 0.5, r.w - 1.0, r.h - 1.0), 4.0, t.border, 1.0);
            }
            _ => {
                if let Some(s) = state {
                    c.fill_round(r, 4.0, s);
                }
            }
        }
        if self.focus == Some(id) {
            c.stroke_round(r.inset(1.0), 4.0, t.text, 2.0);
        }
        if pressed { fg.alpha(0.78) } else { fg }
    }

    pub fn icon_button(&mut self, c: &Canvas, t: &Theme, id: u32, r: Rect, glyph: char, look: Look, tip: &str) {
        let fg = self.control(c, t, id, r, look, tip);
        c.icon(glyph, r, 16.0, fg);
    }

    /// Icon with a chevron that opens a menu.
    pub fn drop_button(&mut self, c: &Canvas, t: &Theme, id: u32, r: Rect, glyph: char, look: Look, tip: &str) {
        let fg = self.control(c, t, id, r, look, tip);
        c.icon(glyph, rect(r.x, r.y, r.w - 16.0, r.h), 16.0, fg);
        c.icon(icon::CHEVRON, rect(r.right() - 22.0, r.y, 16.0, r.h), 8.0, fg);
    }

    pub fn text_button(&mut self, c: &Canvas, t: &Theme, id: u32, r: Rect, label: &str, look: Look) {
        let fg = self.control(c, t, id, r, look, "");
        c.text(label, r, BODY, fg, Align::Center);
    }

    pub fn toggle(&mut self, c: &Canvas, t: &Theme, id: u32, r: Rect, on: bool) {
        self.add(id, r, "");
        let track = rect(r.right() - 40.0, r.y + (r.h - 20.0) / 2.0, 40.0, 20.0);
        let hovered = self.hover == Some(id);
        if on {
            c.fill_round(track, 10.0, if hovered { t.accent.alpha(0.9) } else { t.accent });
            c.ellipse(track.right() - 10.0, track.y + 10.0, 6.5, 6.5, t.on_accent);
        } else {
            c.fill_round(track, 10.0, if hovered { t.hover } else { t.control });
            c.stroke_round(track.inset(0.5), 9.5, t.text2, 1.0);
            c.ellipse(track.x + 10.0, track.y + 10.0, 6.0, 6.0, t.text2);
        }
        if self.focus == Some(id) {
            c.stroke_round(rect(track.x - 3.0, track.y - 3.0, 46.0, 26.0), 13.0, t.text, 2.0);
        }
    }

    /// Paints the tooltip of the hovered widget, kept inside `bounds`.
    pub fn tooltip(&self, c: &Canvas, t: &Theme, bounds: Rect) {
        let Some(id) = self.hover.filter(|_| self.tip_visible) else { return };
        let Some(item) = self.items.iter().rev().find(|i| i.id == id && !i.tip.is_empty()) else { return };
        let (w, h) = c.measure(&item.tip, CAPTION, 400.0);
        let (w, h) = (w + 18.0, h + 12.0);
        let x = (item.rect.center().0 - w / 2.0).clamp(bounds.x + 4.0, (bounds.right() - w - 4.0).max(bounds.x + 4.0));
        let mut y = item.rect.bottom() + 8.0;
        if y + h > bounds.bottom() {
            y = item.rect.y - h - 8.0;
        }
        let r = rect(x, y, w, h);
        c.panel(r, 4.0, t);
        c.text(&item.tip, r, CAPTION, t.text, Align::Center);
    }
}

pub struct MenuItem {
    pub id: u32,
    pub icon: Option<char>,
    pub label: String,
    pub hint: String,
    pub checked: bool,
}

pub fn menu_item(id: u32, icon: char, label: &str) -> MenuItem {
    MenuItem { id, icon: Some(icon), label: label.into(), hint: String::new(), checked: false }
}

impl MenuItem {
    pub fn checked(mut self, on: bool) -> Self {
        self.checked = on;
        self
    }
    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = hint.into();
        self
    }
}

/// Paints a drop-down below `anchor`, kept inside `bounds`.
pub fn menu(ui: &mut Ui, c: &Canvas, t: &Theme, anchor: Rect, bounds: Rect, items: &[MenuItem]) -> Rect {
    const ROW: f32 = 36.0;
    let mut w: f32 = 160.0;
    for i in items {
        let hint = if i.hint.is_empty() { 0.0 } else { c.measure(&i.hint, CAPTION, 400.0).0 + 24.0 };
        w = w.max(c.measure(&i.label, BODY, 400.0).0 + 64.0 + hint);
    }
    let h = items.len() as f32 * ROW + 8.0;
    let x = anchor.x.min(bounds.right() - w - 8.0).max(bounds.x + 8.0);
    let y = (anchor.bottom() + 6.0).min(bounds.bottom() - h - 8.0).max(bounds.y + 4.0);
    let r = rect(x, y, w, h);
    c.panel(r, 8.0, t);
    ui.block(r);
    for (n, i) in items.iter().enumerate() {
        let row = rect(r.x + 4.0, r.y + 4.0 + n as f32 * ROW, r.w - 8.0, ROW - 2.0);
        let fg = ui.control(c, t, i.id, row, Look::Subtle, "");
        if i.checked {
            c.fill_round(row, 4.0, t.hover);
            c.fill_round(rect(row.x, row.y + 9.0, 3.0, row.h - 18.0), 1.5, t.accent);
        }
        if let Some(g) = i.icon {
            c.icon(g, rect(row.x + 6.0, row.y, 28.0, row.h), 16.0, fg);
        }
        c.text(&i.label, rect(row.x + 42.0, row.y, row.w - 46.0, row.h), BODY, fg, Align::Left);
        c.text(&i.hint, rect(row.x, row.y, row.w - 12.0, row.h), CAPTION, t.text2, Align::Right);
    }
    r
}
