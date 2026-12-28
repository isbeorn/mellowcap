//! Markup on top of an image: ink, highlighter, shapes, text and blur, with undo.
//! All coordinates are image pixels.

use crate::gpu::Gpu;
use crate::hdr::{self, Hdr, from_half, to_half};
use crate::image::Image;
use crate::ui::*;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::core::*;
use windows_numerics::Matrix3x2;

pub type Pt = (f32, f32);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tool {
    Select,
    Pen,
    Highlighter,
    Eraser,
    Rect,
    Oval,
    Line,
    Arrow,
    Text,
    Blur,
}

impl Tool {
    pub fn is_shape(self) -> bool {
        matches!(self, Tool::Rect | Tool::Oval | Tool::Line | Tool::Arrow)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Ink { points: Vec<Pt>, color: Color, width: f32 },
    Shape { tool: Tool, a: Pt, b: Pt, color: Color, width: f32 },
    Text { at: Pt, text: String, color: Color, size: f32 },
    Blur { a: Pt, b: Pt },
}

#[derive(Clone, Copy)]
pub struct Style {
    pub color: Color,
    pub width: f32,
}

#[derive(Clone)]
struct State {
    base: Rc<Image>,
    marks: Vec<Rc<Mark>>,
}

enum Drag {
    None,
    Draw,
    Erase,
    /// Moving the selection; last mouse position and whether anything changed.
    Move(Pt, bool),
    /// Resizing the selection by its corner 0..4.
    Resize(usize, bool),
}

pub struct Annotator {
    state: State,
    undo: Vec<State>,
    redo: Vec<State>,
    pub tool: Tool,
    pub pen: Style,
    pub highlighter: Style,
    pub shape: Style,
    pub text: Style,
    live: Option<Mark>,
    drag: Drag,
    pub selected: Option<usize>,
    /// Text mark being typed, with the caret as a byte offset.
    editing: Option<(usize, usize)>,
    /// Incremented on every change that affects the exported image.
    pub revision: u64,
    /// By picture and area. The weak reference keeps the address of the picture from being reused.
    mosaics: std::cell::RefCell<HashMap<(usize, [i32; 4]), (Weak<Image>, Rc<Image>)>>,
}

fn bounds_of(a: Pt, b: Pt) -> Rect {
    rect(a.0.min(b.0), a.1.min(b.1), (a.0 - b.0).abs(), (a.1 - b.1).abs())
}

fn segment_distance(p: Pt, a: Pt, b: Pt) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) };
    ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
}

impl Mark {
    fn hit(&self, p: Pt, slack: f32) -> bool {
        match self {
            Mark::Ink { points, width, .. } => {
                let d = width / 2.0 + slack;
                points.len() == 1 && segment_distance(p, points[0], points[0]) <= d
                    || points.windows(2).any(|s| segment_distance(p, s[0], s[1]) <= d)
            }
            Mark::Shape { tool: Tool::Line | Tool::Arrow, a, b, width, .. } => {
                segment_distance(p, *a, *b) <= width / 2.0 + slack
            }
            Mark::Shape { a, b, .. } | Mark::Blur { a, b } => bounds_of(*a, *b).inset(-slack).contains(p.0, p.1),
            Mark::Text { at, text, size, .. } => {
                let lines = text.split('\n').count() as f32;
                let cols = text.split('\n').map(|l| l.chars().count()).max().unwrap_or(1).max(1) as f32;
                rect(at.0, at.1, cols * size * 0.62, lines * size * 1.35).inset(-slack).contains(p.0, p.1)
            }
        }
    }

    fn translate(&mut self, dx: f32, dy: f32) {
        self.map(|p| (p.0 + dx, p.1 + dy));
    }

    fn map(&mut self, f: impl Fn(Pt) -> Pt) {
        match self {
            Mark::Ink { points, .. } => points.iter_mut().for_each(|p| *p = f(*p)),
            Mark::Shape { a, b, .. } | Mark::Blur { a, b } => {
                *a = f(*a);
                *b = f(*b);
            }
            Mark::Text { at, .. } => *at = f(*at),
        }
    }

    /// The two defining corners, for marks that can be resized.
    fn corners(&self) -> Option<(Pt, Pt)> {
        match self {
            Mark::Shape { a, b, .. } | Mark::Blur { a, b } => Some((*a, *b)),
            _ => None,
        }
    }

    fn handles(&self) -> Vec<Pt> {
        let Some((a, b)) = self.corners() else { return Vec::new() };
        match self {
            Mark::Shape { tool: Tool::Line | Tool::Arrow, .. } => vec![a, b],
            _ => vec![a, b, (a.0, b.1), (b.0, a.1)],
        }
    }

    fn drag_handle(&mut self, handle: usize, p: Pt) {
        if let Mark::Shape { a, b, .. } | Mark::Blur { a, b } = self {
            match handle {
                0 => *a = p,
                1 => *b = p,
                2 => (a.0, b.1) = p,
                _ => (b.0, a.1) = p,
            }
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Mark::Ink { points, .. } => points.is_empty(),
            Mark::Text { text, .. } => text.trim().is_empty(),
            Mark::Shape { a, b, .. } | Mark::Blur { a, b } => (a.0 - b.0).abs() + (a.1 - b.1).abs() < 3.0,
        }
    }
}

impl Annotator {
    pub fn new(base: Image, s: &crate::settings::Settings) -> Self {
        let style = |c, w: u32| Style { color: rgb(c), width: w as f32 };
        Self {
            state: State { base: Rc::new(base), marks: Vec::new() },
            undo: Vec::new(),
            redo: Vec::new(),
            tool: Tool::Select,
            pen: style(s.pen_color, s.pen_width),
            highlighter: style(s.highlighter_color, s.highlighter_width),
            shape: style(s.shape_color, s.shape_width),
            text: style(s.text_color, s.text_size),
            live: None,
            drag: Drag::None,
            selected: None,
            editing: None,
            revision: 0,
            mosaics: Default::default(),
        }
    }

    pub fn base(&self) -> &Rc<Image> {
        &self.state.base
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn is_editing_text(&self) -> bool {
        self.editing.is_some()
    }

    fn checkpoint(&mut self) {
        self.undo.push(self.state.clone());
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.revision += 1;
    }

    pub fn undo(&mut self) {
        self.finish_text();
        if let Some(s) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.state, s));
            self.selected = None;
            self.revision += 1;
        }
    }

    pub fn redo(&mut self) {
        self.finish_text();
        if let Some(s) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.state, s));
            self.selected = None;
            self.revision += 1;
        }
    }

    pub fn set_tool(&mut self, tool: Tool) {
        self.finish_text();
        self.selected = None;
        self.tool = tool;
    }

    pub fn style_mut(&mut self) -> Option<&mut Style> {
        match self.tool {
            Tool::Pen => Some(&mut self.pen),
            Tool::Highlighter => Some(&mut self.highlighter),
            Tool::Text => Some(&mut self.text),
            t if t.is_shape() => Some(&mut self.shape),
            _ => None,
        }
    }

    pub fn erase_all(&mut self) {
        self.finish_text();
        if !self.state.marks.is_empty() {
            self.checkpoint();
            self.state.marks.clear();
            self.selected = None;
        }
    }

    pub fn delete_selected(&mut self) -> bool {
        match self.selected.take() {
            Some(i) if i < self.state.marks.len() => {
                self.checkpoint();
                self.state.marks.remove(i);
                true
            }
            _ => false,
        }
    }

    pub fn crop(&mut self, x: u32, y: u32, w: u32, h: u32) {
        self.finish_text();
        self.checkpoint();
        self.selected = None;
        self.state.base = Rc::new(self.state.base.crop(x, y, w, h));
        self.map_marks(|m| m.translate(-(x as f32), -(y as f32)));
    }

    /// Rotates by 90 degrees clockwise. Text stays upright at its rotated position.
    pub fn rotate(&mut self) {
        self.finish_text();
        self.checkpoint();
        self.selected = None;
        let src = self.state.base.clone();
        let out = Image {
            width: src.height,
            height: src.width,
            data: rotated(&src.data, src.size()),
            hdr: src.hdr.as_ref().map(|h| Arc::new(Hdr::new(h.white, rotated(&h.data, src.size())))),
        };
        let h = src.height as f32;
        self.state.base = Rc::new(out);
        self.map_marks(|m| m.map(|p| (h - p.1, p.0)));
    }

    fn map_marks(&mut self, f: impl Fn(&mut Mark)) {
        for m in &mut self.state.marks {
            f(Rc::make_mut(m));
        }
    }

    // --- mouse -----------------------------------------------------------------------------

    fn mark_at(&self, p: Pt, slack: f32) -> Option<usize> {
        self.state.marks.iter().rposition(|m| m.hit(p, slack))
    }

    /// `slack` is the hit tolerance in image pixels.
    pub fn mouse_down(&mut self, p: Pt, slack: f32) {
        if self.editing.is_some() {
            let same = self.editing.map(|e| e.0) == self.mark_at(p, slack);
            if same {
                return;
            }
            self.finish_text();
            if self.tool == Tool::Text {
                return;
            }
        }
        match self.tool {
            Tool::Pen | Tool::Highlighter => {
                let (s, a) = if self.tool == Tool::Pen { (self.pen, 1.0) } else { (self.highlighter, 0.45) };
                self.live = Some(Mark::Ink { points: vec![p], color: s.color.alpha(a), width: s.width });
                self.drag = Drag::Draw;
            }
            Tool::Eraser => {
                self.drag = Drag::Erase;
                self.erase_at(p, slack);
            }
            Tool::Blur => {
                self.live = Some(Mark::Blur { a: p, b: p });
                self.drag = Drag::Draw;
            }
            Tool::Text => match self.mark_at(p, slack) {
                Some(i) if matches!(*self.state.marks[i], Mark::Text { .. }) => self.edit_text(i),
                _ => {
                    self.checkpoint();
                    let s = self.text;
                    let at = (p.0, p.1 - s.width * 0.7);
                    self.state.marks.push(Rc::new(Mark::Text { at, text: String::new(), color: s.color, size: s.width }));
                    self.editing = Some((self.state.marks.len() - 1, 0));
                }
            },
            Tool::Select => {
                if let Some(i) = self.selected {
                    let hit = |h: &Pt| (h.0 - p.0).abs() <= slack * 1.5 && (h.1 - p.1).abs() <= slack * 1.5;
                    if let Some(h) = self.state.marks[i].handles().iter().position(hit) {
                        self.drag = Drag::Resize(h, false);
                        return;
                    }
                }
                self.selected = self.mark_at(p, slack);
                self.drag = if self.selected.is_some() { Drag::Move(p, false) } else { Drag::None };
            }
            tool => {
                let s = self.shape;
                self.live = Some(Mark::Shape { tool, a: p, b: p, color: s.color, width: s.width });
                self.drag = Drag::Draw;
            }
        }
    }

    fn edit_text(&mut self, i: usize) {
        let Mark::Text { text, .. } = &*self.state.marks[i] else { return };
        let len = text.len();
        self.checkpoint();
        self.selected = None;
        self.editing = Some((i, len));
    }

    /// Double click on text edits it. Returns true if handled.
    pub fn double_click(&mut self, p: Pt, slack: f32) -> bool {
        match self.mark_at(p, slack) {
            Some(i) if matches!(*self.state.marks[i], Mark::Text { .. }) => {
                self.edit_text(i);
                true
            }
            _ => false,
        }
    }

    /// `constrain` (Shift) keeps squares, circles and 45 degree lines.
    pub fn mouse_move(&mut self, p: Pt, constrain: bool, slack: f32) {
        let constrained = |a: Pt, line: bool| {
            if !constrain {
                return p;
            }
            let (dx, dy) = (p.0 - a.0, p.1 - a.1);
            if line {
                let step = std::f32::consts::FRAC_PI_4;
                let angle = (dy.atan2(dx) / step).round() * step;
                let len = dx.hypot(dy);
                return (a.0 + len * angle.cos(), a.1 + len * angle.sin());
            }
            let d = dx.abs().max(dy.abs());
            (a.0 + d.copysign(dx), a.1 + d.copysign(dy))
        };
        match self.drag {
            Drag::None => {}
            Drag::Draw => match self.live.as_mut() {
                Some(Mark::Ink { points, .. }) => {
                    if constrain {
                        points.truncate(1);
                        points.push(p);
                    } else if points.last().is_none_or(|l| (l.0 - p.0).abs() + (l.1 - p.1).abs() >= 1.0) {
                        points.push(p);
                    }
                }
                Some(Mark::Shape { tool, a, b, .. }) => {
                    *b = constrained(*a, matches!(tool, Tool::Line | Tool::Arrow));
                }
                Some(Mark::Blur { b, .. }) => *b = p,
                _ => {}
            },
            Drag::Erase => self.erase_at(p, slack),
            Drag::Move(last, moved) => {
                if let Some(i) = self.selected {
                    if !moved {
                        self.checkpoint();
                    }
                    Rc::make_mut(&mut self.state.marks[i]).translate(p.0 - last.0, p.1 - last.1);
                    self.drag = Drag::Move(p, true);
                }
            }
            Drag::Resize(h, moved) => {
                if let Some(i) = self.selected {
                    if !moved {
                        self.checkpoint();
                    }
                    Rc::make_mut(&mut self.state.marks[i]).drag_handle(h, p);
                    self.drag = Drag::Resize(h, true);
                }
            }
        }
    }

    pub fn mouse_up(&mut self) {
        if let Some(mark) = self.live.take()
            && !mark.is_empty()
        {
            self.checkpoint();
            self.state.marks.push(Rc::new(mark));
        }
        if matches!(self.drag, Drag::Move(_, true) | Drag::Resize(_, true)) {
            self.revision += 1;
        }
        self.drag = Drag::None;
    }

    fn erase_at(&mut self, p: Pt, slack: f32) {
        while let Some(i) = self.mark_at(p, slack) {
            self.checkpoint();
            self.state.marks.remove(i);
        }
    }

    // --- text ------------------------------------------------------------------------------

    pub fn finish_text(&mut self) {
        if let Some((i, _)) = self.editing.take() {
            let before = self.undo.last().and_then(|s| s.marks.get(i));
            let unchanged = before == Some(&self.state.marks[i]);
            let empty = self.state.marks[i].is_empty();
            if empty {
                self.state.marks.remove(i);
            }
            if unchanged || empty && before.is_none() {
                // Nothing happened: take back the checkpoint made when editing began.
                self.undo.pop();
                self.revision -= 1;
            } else {
                self.revision += 1;
            }
        }
    }

    pub fn type_text(&mut self, s: &str) {
        let Some((i, caret)) = self.editing else { return };
        if let Mark::Text { text, .. } = Rc::make_mut(&mut self.state.marks[i]) {
            text.insert_str(caret, s);
            self.editing = Some((i, caret + s.len()));
        }
    }

    /// Handles caret and deletion keys. Returns true if the key was used.
    pub fn text_key(&mut self, vk: u16) -> bool {
        let Some((i, caret)) = self.editing else { return false };
        let Mark::Text { text, .. } = Rc::make_mut(&mut self.state.marks[i]) else { return false };
        let prev = text[..caret].char_indices().next_back().map_or(0, |c| c.0);
        let next = text[caret..].chars().next().map_or(caret, |c| caret + c.len_utf8());
        let line_start = text[..caret].rfind('\n').map_or(0, |p| p + 1);
        let line_end = text[caret..].find('\n').map_or(text.len(), |p| caret + p);
        let caret = match vk {
            0x08 => {
                text.replace_range(prev..caret, "");
                prev
            }
            0x2e => {
                text.replace_range(caret..next, "");
                caret
            }
            0x25 => prev,
            0x27 => next,
            0x24 => line_start,
            0x23 => line_end,
            0x26 | 0x28 => {
                let column = text[line_start..caret].chars().count();
                let (start, end) = if vk == 0x26 {
                    if line_start == 0 {
                        return true;
                    }
                    (text[..line_start - 1].rfind('\n').map_or(0, |p| p + 1), line_start - 1)
                } else {
                    if line_end == text.len() {
                        return true;
                    }
                    (line_end + 1, text[line_end + 1..].find('\n').map_or(text.len(), |p| line_end + 1 + p))
                };
                text[start..end].char_indices().nth(column).map_or(end, |(o, _)| start + o)
            }
            _ => return false,
        };
        self.editing = Some((i, caret));
        true
    }

    // --- drawing ---------------------------------------------------------------------------

    /// Draws all marks. The canvas transform must map image pixels to the target and is given
    /// as `m` so hairlines and handles can stay constant in size.
    pub fn draw(&self, c: &Canvas, m: Matrix3x2, decorations: bool) {
        c.transform(&m);
        for mark in self.state.marks.iter().map(|m| &**m).chain(self.live.as_ref()) {
            self.draw_mark(c, mark);
        }
        if !decorations {
            return;
        }
        let px = 1.0 / m.M11.max(0.01);
        if let Some(mark) = self.selected.and_then(|i| self.state.marks.get(i)) {
            for h in mark.handles() {
                c.ellipse(h.0, h.1, 6.0 * px, 6.0 * px, rgb(0xffffff));
                c.ring(h.0, h.1, 6.0 * px, rgb(0x0078d4), 2.0 * px);
            }
            if let Mark::Text { at, text, size, .. } = &**mark {
                let (w, h) = c.measure(text, Font { size: *size, bold: true }, 1.0e5);
                c.stroke(rect(at.0, at.1, w, h).inset(-4.0 * px), rgb(0x0078d4), 1.5 * px);
            }
            if let Mark::Ink { points, width, .. } = &**mark {
                let min = points.iter().fold((f32::MAX, f32::MAX), |a, p| (a.0.min(p.0), a.1.min(p.1)));
                let max = points.iter().fold((f32::MIN, f32::MIN), |a, p| (a.0.max(p.0), a.1.max(p.1)));
                c.stroke(bounds_of(min, max).inset(-width / 2.0 - 3.0 * px), rgb(0x0078d4), 1.5 * px);
            }
        }
        if let Some((i, caret)) = self.editing
            && let Mark::Text { at, text, size, .. } = &*self.state.marks[i]
        {
            let layout = c.layout(text, Font { size: *size, bold: true }, 1.0e5, Align::Left);
            let pos = text[..caret].encode_utf16().count() as u32;
            let (mut x, mut y, mut hit) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
            let _ = unsafe { layout.HitTestTextPosition(pos, false, &mut x, &mut y, &mut hit) };
            let (w, h) = c.measure(text, Font { size: *size, bold: true }, 1.0e5);
            c.stroke(rect(at.0, at.1, w.max(size * 0.5), h).inset(-4.0 * px), rgb(0x0078d4), 1.0 * px);
            c.fill(rect(at.0 + x, at.1 + y, 2.0 * px, hit.height.max(size * 1.2)), rgb(0x0078d4));
        }
    }

    fn draw_mark(&self, c: &Canvas, mark: &Mark) {
        match mark {
            Mark::Ink { points, color, width } => {
                if let [p] = points[..] {
                    c.ellipse(p.0, p.1, width / 2.0, width / 2.0, *color);
                } else if let Ok(g) = ink_geometry(c.gpu, points) {
                    unsafe { c.dc.DrawGeometry(&g, c.brush(*color), *width, c.round) };
                }
            }
            Mark::Shape { tool, a, b, color, width } => match tool {
                Tool::Rect => c.stroke_round(bounds_of(*a, *b), width.min(4.0), *color, *width),
                Tool::Oval => {
                    let r = bounds_of(*a, *b);
                    let (cx, cy) = r.center();
                    let e = D2D1_ELLIPSE { point: vec2(cx, cy), radiusX: r.w / 2.0, radiusY: r.h / 2.0 };
                    unsafe { c.dc.DrawEllipse(&e, c.brush(*color), *width, None) };
                }
                Tool::Arrow => {
                    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                    let len = dx.hypot(dy).max(0.001);
                    let head = (width * 4.0 + 6.0).min(len);
                    let (ux, uy) = (dx / len, dy / len);
                    c.line(*a, *b, *color, *width);
                    for side in [-1.0, 1.0] {
                        let p = (
                            b.0 - head * (ux * 0.8 + side * uy * 0.55),
                            b.1 - head * (uy * 0.8 - side * ux * 0.55),
                        );
                        c.line(*b, p, *color, *width);
                    }
                }
                _ => c.line(*a, *b, *color, *width),
            },
            Mark::Text { at, text, color, size } => {
                let layout = c.layout(text, Font { size: *size, bold: true }, 1.0e5, Align::Left);
                unsafe {
                    c.dc.DrawTextLayout(
                        vec2(at.0, at.1),
                        &layout,
                        c.brush(*color),
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    )
                };
            }
            Mark::Blur { a, b } => {
                let r = bounds_of(*a, *b);
                if let Some((area, img)) = self.mosaic(r)
                    && let Ok(bmp) = c.white.map_or_else(|| upload(c.dc, &img), |w| upload_linear(c.dc, &img, w))
                {
                    unsafe {
                        c.dc.DrawBitmap(&bmp, Some(&area.d2d()), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None)
                    };
                }
            }
        }
    }

    /// Averages 14 px blocks, which removes the detail instead of only smearing it.
    fn mosaic(&self, r: Rect) -> Option<(Rect, Rc<Image>)> {
        const BLOCK: i32 = 14;
        let base = &self.state.base;
        let x0 = (r.x.round() as i32).clamp(0, base.width as i32);
        let y0 = (r.y.round() as i32).clamp(0, base.height as i32);
        let x1 = (r.right().round() as i32).clamp(0, base.width as i32);
        let y1 = (r.bottom().round() as i32).clamp(0, base.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let area = rect(x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32);
        let key = (Rc::as_ptr(base) as usize, [x0, y0, x1, y1]);
        let mut cache = self.mosaics.borrow_mut();
        if let Some(img) = cache.get(&key) {
            return Some((area, img.1.clone()));
        }
        let (bw, bh) = (((x1 - x0) / BLOCK).max(1), ((y1 - y0) / BLOCK).max(1));
        let mut out = Image::new(bw as u32, bh as u32);
        let mut light = vec![0; if base.hdr.is_some() { out.data.len() } else { 0 }];
        for by in 0..bh {
            for bx in 0..bw {
                let (sx, ex) = (x0 + (x1 - x0) * bx / bw, x0 + (x1 - x0) * (bx + 1) / bw);
                let (sy, ey) = (y0 + (y1 - y0) * by / bh, y0 + (y1 - y0) * (by + 1) / bh);
                let mut sum = [0u32; 4];
                for y in sy..ey {
                    for x in sx..ex {
                        let p = base.pixel(x as u32, y as u32);
                        (0..4).for_each(|i| sum[i] += p[i] as u32);
                    }
                }
                let n = ((ex - sx) * (ey - sy)).max(1) as u32;
                let o = ((by * bw + bx) * 4) as usize;
                (0..4).for_each(|i| out.data[o + i] = (sum[i] / n) as u8);
                if let Some(h) = &base.hdr {
                    let mut sum = [0f32; 3];
                    for y in sy..ey {
                        let row = &h.data[(y * base.width as i32 + sx) as usize * 4..][..(ex - sx) as usize * 4];
                        row.chunks_exact(4).for_each(|p| (0..3).for_each(|i| sum[i] += from_half(p[i])));
                    }
                    (0..3).for_each(|i| light[o + i] = to_half(sum[i] / n as f32));
                }
            }
        }
        out.hdr = base.hdr.as_ref().map(|h| Arc::new(Hdr::new(h.white, light)));
        if cache.len() > 64 {
            cache.clear();
        }
        let out = Rc::new(out);
        cache.insert(key, (Rc::downgrade(base), out.clone()));
        Some((area, out))
    }

    /// Flattens image and marks into the final picture.
    pub fn export(&self, gpu: &Rc<Gpu>) -> Result<Image> {
        if self.state.marks.is_empty() {
            return Ok((*self.state.base).clone());
        }
        let (w, h) = self.state.base.size();
        let mut img = gpu.read_bgra(&self.flatten(gpu, None)?, 0, 0, w, h)?;
        for p in img.data.chunks_exact_mut(4).filter(|p| p[3] != 255 && p[3] != 0) {
            let a = p[3] as u32;
            (0..3).for_each(|i| p[i] = ((p[i] as u32 * 255 + a / 2) / a).min(255) as u8);
        }
        if let Some(hdr) = &self.state.base.hdr {
            let tex = self.flatten(gpu, Some(hdr.white))?;
            let mut data: Vec<u16> = gpu.read(&tex, DXGI_FORMAT_R16G16B16A16_FLOAT, 0, 0, w, h)?;
            for p in data.chunks_exact_mut(4) {
                let a = from_half(p[3]);
                if a > 0.0 && a < 1.0 {
                    (0..3).for_each(|i| p[i] = to_half(from_half(p[i]) / a));
                }
            }
            img.hdr = Some(Arc::new(Hdr::new(hdr.white, data)));
        }
        Ok(img)
    }

    /// Draws image and marks into a texture with premultiplied alpha. With `white`, the scRGB
    /// value of SDR white, it holds the HDR side.
    fn flatten(&self, gpu: &Rc<Gpu>, white: Option<f32>) -> Result<ID3D11Texture2D> {
        let (w, h) = self.state.base.size();
        let format = if white.is_some() { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        unsafe {
            let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            let tex = gpu.texture(w, h, format, bind)?;
            let dc = gpu.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let target = dc.CreateBitmapFromDxgiSurface(&tex.cast::<IDXGISurface>()?, None)?;
            let base = &self.state.base;
            let base = white.map_or_else(|| upload(&dc, base), |v| upload_linear(&dc, base, v))?;
            let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
            let round = round_stroke(gpu)?;
            let formats = Default::default();
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(None);
            let c = Canvas {
                gpu,
                dc: &dc,
                brush: &brush,
                round: &round,
                formats: &formats,
                white,
                scale: 1.0,
                origin: (0.0, 0.0),
            };
            c.pixels(0.0, 0.0);
            dc.DrawBitmap(&base, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
            self.draw(&c, Matrix3x2::identity(), false);
            dc.EndDraw(None, None)?;
            Ok(tex)
        }
    }
}

/// Turns pixels of four values by 90 degrees clockwise.
fn rotated<T: Copy + Default>(src: &[T], (w, h): (u32, u32)) -> Vec<T> {
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![T::default(); src.len()];
    for (y, row) in src.chunks_exact(w * 4).enumerate() {
        for (x, p) in row.chunks_exact(4).enumerate() {
            out[(x * h + h - 1 - y) * 4..][..4].copy_from_slice(p);
        }
    }
    out
}

/// Smooth curve through the sampled points.
fn ink_geometry(gpu: &Gpu, points: &[Pt]) -> Result<ID2D1PathGeometry1> {
    unsafe {
        let g = gpu.d2d_factory.CreatePathGeometry()?;
        let sink = g.Open()?;
        let v = |p: Pt| vec2(p.0, p.1);
        let mid = |a: Pt, b: Pt| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
        sink.BeginFigure(v(points[0]), D2D1_FIGURE_BEGIN_HOLLOW);
        for w in points.windows(2).skip(1) {
            sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: v(w[0]), point2: v(mid(w[0], w[1])) });
        }
        sink.AddLine(v(points[points.len() - 1]));
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close()?;
        Ok(g)
    }
}

/// Uploads an image as a premultiplied Direct2D bitmap.
pub fn upload(dc: &ID2D1DeviceContext, img: &Image) -> Result<ID2D1Bitmap1> {
    let premultiplied;
    let data = if img.is_opaque() {
        &img.data
    } else {
        premultiplied = img
            .data
            .chunks_exact(4)
            .flat_map(|p| {
                let m = |c: u8| ((c as u32 * p[3] as u32 + 127) / 255) as u8;
                [m(p[0]), m(p[1]), m(p[2]), p[3]]
            })
            .collect::<Vec<u8>>();
        &premultiplied
    };
    bitmap(dc, img.size(), data, DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED)
}

/// Uploads an image for scRGB targets: its HDR side, or its colours with SDR white at `white`.
fn upload_linear(dc: &ID2D1DeviceContext, img: &Image, white: f32) -> Result<ID2D1Bitmap1> {
    let converted;
    let light = match &img.hdr {
        Some(h) => &h.data,
        None => {
            converted = hdr::from_sdr(img, white);
            &converted
        }
    };
    if img.is_opaque() {
        return bitmap(dc, img.size(), light, DXGI_FORMAT_R16G16B16A16_FLOAT, D2D1_ALPHA_MODE_IGNORE);
    }
    let premultiplied: Vec<u16> = light
        .chunks_exact(4)
        .zip(img.data.chunks_exact(4))
        .flat_map(|(p, sdr)| {
            let a = sdr[3] as f32 / 255.0;
            let m = |v: u16| to_half(from_half(v) * a);
            [m(p[0]), m(p[1]), m(p[2]), to_half(a)]
        })
        .collect();
    bitmap(dc, img.size(), &premultiplied, DXGI_FORMAT_R16G16B16A16_FLOAT, D2D1_ALPHA_MODE_PREMULTIPLIED)
}

/// `data` has four values per pixel.
fn bitmap<T>(
    dc: &ID2D1DeviceContext,
    (width, height): (u32, u32),
    data: &[T],
    format: DXGI_FORMAT,
    alpha: D2D1_ALPHA_MODE,
) -> Result<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format, alphaMode: alpha },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let pitch = width * 4 * size_of::<T>() as u32;
    unsafe { dc.CreateBitmap(D2D_SIZE_U { width, height }, Some(data.as_ptr().cast()), pitch, &props) }
}

/// Clips a rectangle to the image and rounds it to whole pixels.
pub fn snap(r: Rect, w: u32, h: u32) -> RECT {
    RECT {
        left: (r.x.round() as i32).clamp(0, w as i32),
        top: (r.y.round() as i32).clamp(0, h as i32),
        right: (r.right().round() as i32).clamp(0, w as i32),
        bottom: (r.bottom().round() as i32).clamp(0, h as i32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn blank(w: u32, h: u32) -> Annotator {
        let mut img = Image::new(w, h);
        img.data.fill(255);
        Annotator::new(img, &Settings::default())
    }

    fn stroke(a: &mut Annotator, tool: Tool, from: Pt, to: Pt) {
        a.set_tool(tool);
        a.mouse_down(from, 4.0);
        a.mouse_move(to, false, 4.0);
        a.mouse_up();
    }

    #[test]
    fn undo_redo_and_eraser() {
        let mut a = blank(100, 100);
        stroke(&mut a, Tool::Pen, (10.0, 10.0), (90.0, 10.0));
        stroke(&mut a, Tool::Rect, (20.0, 40.0), (60.0, 80.0));
        assert_eq!(a.state.marks.len(), 2);
        a.undo();
        assert_eq!(a.state.marks.len(), 1);
        a.redo();
        assert_eq!(a.state.marks.len(), 2);
        a.set_tool(Tool::Eraser);
        a.mouse_down((50.0, 11.0), 4.0);
        a.mouse_up();
        assert_eq!(a.state.marks.len(), 1);
        a.undo();
        assert_eq!(a.state.marks.len(), 2);
    }

    #[test]
    fn crop_moves_marks_and_undo_restores_the_image() {
        let mut a = blank(100, 80);
        stroke(&mut a, Tool::Line, (50.0, 50.0), (60.0, 60.0));
        a.crop(40, 30, 40, 40);
        assert_eq!((a.base().width, a.base().height), (40, 40));
        assert_eq!(a.state.marks[0].corners().unwrap().0, (10.0, 20.0));
        a.undo();
        assert_eq!((a.base().width, a.base().height), (100, 80));
    }

    #[test]
    fn blur_follows_the_picture() {
        for i in 0..50 {
            let mut a = blank(400, 100);
            for (x, p) in Rc::make_mut(&mut a.state.base).data.chunks_exact_mut(4).enumerate() {
                p[..3].fill(if x % 400 < 200 { 0 } else { 200 });
            }
            a.crop(0, 0, 200, 100);
            let area = rect(10.0, 10.0, 60.0, 60.0);
            assert_eq!(a.mosaic(area).unwrap().1.data[0], 0);
            a.undo();
            a.crop(200, 0, 200, 100);
            assert_eq!(a.mosaic(area).unwrap().1.data[0], 200, "pixels of the first crop in round {i}");
        }
    }

    #[test]
    fn rotation_four_times_is_identity() {
        let mut a = blank(5, 3);
        let base = Rc::make_mut(&mut a.state.base);
        base.data[4] = 7;
        base.hdr = Some(Arc::new(Hdr::new(1.0, base.data.iter().map(|v| *v as u16).collect())));
        let before = a.base().data.clone();
        for _ in 0..4 {
            a.rotate();
            let b = a.base();
            assert!(b.data.iter().zip(&b.hdr.as_ref().unwrap().data).all(|(a, b)| *a as u16 == *b));
        }
        assert_eq!(a.base().data, before);
    }

    #[test]
    fn text_editing() {
        let mut a = blank(100, 100);
        a.set_tool(Tool::Text);
        a.mouse_down((10.0, 40.0), 4.0);
        a.type_text("Größe");
        a.text_key(0x25);
        a.text_key(0x08);
        a.type_text("ss\nx");
        a.text_key(0x26);
        a.text_key(0x24);
        a.type_text(">");
        a.finish_text();
        let Mark::Text { text, .. } = &*a.state.marks[0] else { panic!() };
        assert_eq!(text, ">Gröss\nxe");
        // An empty text box leaves no trace.
        a.mouse_down((190.0, 190.0), 1.0);
        a.finish_text();
        assert_eq!((a.state.marks.len(), a.undo.len(), a.revision), (1, 1, 2));
        // Neither does opening one without changing it.
        a.mouse_down((15.0, 45.0), 1.0);
        assert!(a.is_editing_text());
        a.finish_text();
        assert_eq!((a.state.marks.len(), a.undo.len(), a.revision), (1, 1, 2));
    }

    #[test]
    fn export_draws_marks_and_blur_hides_detail() {
        let gpu = Rc::new(Gpu::new().unwrap());
        let mut a = blank(200, 100);
        for (i, p) in Rc::make_mut(&mut a.state.base).data.chunks_exact_mut(4).enumerate() {
            let v = if i % 2 == 0 { 0 } else { 255 };
            p.copy_from_slice(&[v, v, v, 255]);
        }
        stroke(&mut a, Tool::Blur, (100.0, 0.0), (200.0, 100.0));
        stroke(&mut a, Tool::Pen, (10.0, 50.0), (60.0, 50.0));
        // The HDR side: the same stripes, but the bright ones at five times SDR white.
        let light = a.base().data.chunks_exact(4).flat_map(|p| [if p[0] == 0 { 0 } else { to_half(15.0) }; 4]).collect();
        Rc::make_mut(&mut a.state.base).hdr = Some(Arc::new(Hdr::new(3.0, light)));
        let img = a.export(&gpu).unwrap();
        let hdr = img.hdr.clone().unwrap();
        let at = |x: usize| [0, 1, 2].map(|c| from_half(hdr.data[(50 * 200 + x) * 4 + c]));
        assert_eq!((at(0), at(1)), ([0.0; 3], [15.0; 3]));
        let red = [0xe8, 0x12, 0x24].map(|c| srgb_to_linear(c as f32 / 255.0) * 3.0);
        assert!(at(30).iter().zip(red).all(|(a, b)| (a - b).abs() < 0.01), "{:?} instead of {red:?}", at(30));
        for x in 110..190 {
            // Blocks are 14 or 15 pixels wide, so one stripe more or less.
            assert!((at(x)[0] - 7.5).abs() < 0.6, "detail left at {x}: {:?}", at(x));
        }
        assert_eq!(img.pixel(30, 50), [0x24, 0x12, 0xe8, 255]);
        assert_eq!(img.pixel(0, 0), [0, 0, 0, 255]);
        assert_eq!(img.pixel(1, 0), [255, 255, 255, 255]);
        let (p, q) = (img.pixel(150, 50), img.pixel(151, 50));
        assert!((100..156).contains(&p[0]) && p[0].abs_diff(q[0]) < 4, "{p:?} {q:?}");
    }
}
