//! Markup tool buttons and flyouts, shared by the editor and quick markup.

use crate::annot::{Annotator, Tool};
use crate::settings::tr;
use crate::ui::*;

pub const FIRST: u32 = 100;
const PEN: u32 = 100;
const HIGHLIGHTER: u32 = 101;
const ERASER: u32 = 102;
const SHAPES: u32 = 103;
const TEXT: u32 = 104;
const BLUR: u32 = 105;
const UNDO: u32 = 106;
const REDO: u32 = 107;
const SELECT: u32 = 108;
const ERASE_ALL: u32 = 109;
pub const CROP: u32 = 110;
const SHAPE_RECT: u32 = 120;
const COLORS: u32 = 140;
pub const SLIDER: u32 = 170;

const PALETTE: [u32; 24] = [
    0x000000, 0x5d5d5d, 0xa0a0a0, 0xffffff, 0x8b0000, 0xe81224, 0xff4500, 0xff8c00, //
    0xffe600, 0xb5e61d, 0x26e600, 0x107c10, 0x00b7c3, 0x00a2ed, 0x0063b1, 0x0000cd, //
    0x5b2e90, 0xb146c2, 0xff0066, 0xffb3d9, 0xffcc99, 0xffff99, 0xb3ffb3, 0x99d9ff,
];

pub enum Effect {
    None,
    OpenStyle,
    OpenShapes,
    /// The open flyout stays.
    KeepOpen,
}

fn tools(crop: bool) -> Vec<(u32, char, &'static str)> {
    let mut v = vec![
        (SELECT, '\u{e8b0}', tr("Select", "Auswählen")),
        (PEN, icon::PEN, tr("Ballpoint pen", "Kugelschreiber")),
        (HIGHLIGHTER, icon::HIGHLIGHTER, tr("Highlighter", "Textmarker")),
        (ERASER, icon::ERASER, tr("Eraser", "Radierer")),
        (SHAPES, icon::SHAPES, tr("Shapes", "Formen")),
        (TEXT, icon::TEXT, tr("Text", "Text")),
        (BLUR, icon::BLUR, tr("Blur (Ctrl + U)", "Weichzeichnen (Strg + U)")),
    ];
    if crop {
        v.push((CROP, icon::CROP, tr("Image crop", "Bild zuschneiden")));
    }
    v
}

const B: f32 = 40.0;
const G: f32 = 2.0;

pub fn width(crop: bool) -> f32 {
    (tools(crop).len() + 2) as f32 * (B + G) + 9.0
}

fn id_of(tool: Tool) -> u32 {
    match tool {
        Tool::Select => SELECT,
        Tool::Pen => PEN,
        Tool::Highlighter => HIGHLIGHTER,
        Tool::Eraser => ERASER,
        Tool::Text => TEXT,
        Tool::Blur => BLUR,
        _ => SHAPES,
    }
}

pub fn paint(ui: &mut Ui, c: &Canvas, t: &Theme, a: &Annotator, mut x: f32, y: f32, crop: bool) {
    let active = id_of(a.tool);
    for (id, glyph, tip) in tools(crop) {
        let r = rect(x, y, B, B);
        ui.icon_button(c, t, id, r, glyph, if id == active { Look::Checked } else { Look::Subtle }, tip);
        let ink = match id {
            PEN => Some(a.pen.color),
            HIGHLIGHTER => Some(a.highlighter.color),
            _ => None,
        };
        if let Some(color) = ink {
            c.fill_round(rect(r.right() - 13.0, r.y + 6.0, 7.0, 7.0), 3.5, color);
        }
        x += B + G;
    }
    c.fill(rect(x + 4.0, y + 6.0, 1.0, 28.0), t.border);
    x += 9.0;
    let look = |on: bool| if on { Look::Subtle } else { Look::Disabled };
    let undo = tr("Undo (Ctrl + Z)", "Rückgängig (Strg + Z)");
    let redo = tr("Redo (Ctrl + Y)", "Wiederholen (Strg + Y)");
    ui.icon_button(c, t, UNDO, rect(x, y, B, B), icon::UNDO, look(a.can_undo()), undo);
    ui.icon_button(c, t, REDO, rect(x + B + G, y, B, B), icon::REDO, look(a.can_redo()), redo);
}

pub fn command(a: &mut Annotator, id: u32) -> Effect {
    let pick = |a: &mut Annotator, tool: Tool| {
        // Clicking the active tool opens its options.
        if a.tool == tool {
            return Effect::OpenStyle;
        }
        a.set_tool(tool);
        Effect::None
    };
    match id {
        SELECT => a.set_tool(Tool::Select),
        PEN => return pick(a, Tool::Pen),
        HIGHLIGHTER => return pick(a, Tool::Highlighter),
        ERASER => return pick(a, Tool::Eraser),
        TEXT => return pick(a, Tool::Text),
        BLUR => a.set_tool(Tool::Blur),
        SHAPES => {
            if !a.tool.is_shape() {
                a.set_tool(Tool::Rect);
            }
            return Effect::OpenShapes;
        }
        UNDO => a.undo(),
        REDO => a.redo(),
        ERASE_ALL => a.erase_all(),
        i if (SHAPE_RECT..SHAPE_RECT + 4).contains(&i) => {
            a.set_tool([Tool::Rect, Tool::Oval, Tool::Line, Tool::Arrow][(i - SHAPE_RECT) as usize]);
            return Effect::KeepOpen;
        }
        i if (COLORS..COLORS + PALETTE.len() as u32).contains(&i) => {
            if let Some(s) = a.style_mut() {
                s.color = rgb(PALETTE[(i - COLORS) as usize]);
            }
            remember(a);
            return Effect::KeepOpen;
        }
        SLIDER => {
            remember(a);
            return Effect::KeepOpen;
        }
        _ => {}
    }
    Effect::None
}

fn remember(a: &Annotator) {
    let (pen, hi, shape, text) = (a.pen, a.highlighter, a.shape, a.text);
    crate::app::update_settings(|s| {
        (s.pen_color, s.pen_width) = (pen.color.hex(), pen.width as u32);
        (s.highlighter_color, s.highlighter_width) = (hi.color.hex(), hi.width as u32);
        (s.shape_color, s.shape_width) = (shape.color.hex(), shape.width as u32);
        (s.text_color, s.text_size) = (text.color.hex(), text.width as u32);
    });
}

fn range(tool: Tool) -> (f32, f32) {
    match tool {
        Tool::Highlighter => (8.0, 60.0),
        Tool::Text => (12.0, 120.0),
        _ => (1.0, 24.0),
    }
}

pub fn slide(a: &mut Annotator, track: Rect, x: f32) {
    let (min, max) = range(a.tool);
    let f = ((x - track.x - 8.0) / (track.w - 16.0)).clamp(0.0, 1.0);
    if let Some(s) = a.style_mut() {
        s.width = (min + f * (max - min)).round();
    }
}

fn paint_options(ui: &mut Ui, c: &Canvas, t: &Theme, a: &mut Annotator, x: f32, y: f32) {
    let (min, max) = range(a.tool);
    let label = if a.tool == Tool::Text { tr("Size", "Größe") } else { tr("Thickness", "Stärke") };
    let Some(style) = a.style_mut().map(|s| *s) else { return };
    for (i, hex) in PALETTE.iter().enumerate() {
        let r = rect(x + (i % 8) as f32 * 32.0, y + (i / 8) as f32 * 32.0, 30.0, 30.0);
        ui.control(c, t, COLORS + i as u32, r, Look::Subtle, "");
        let (cx, cy) = r.center();
        c.ellipse(cx, cy, 10.0, 10.0, rgb(*hex));
        c.ring(cx, cy, 10.0, t.border, 1.0);
        if style.color.hex() == *hex {
            c.ring(cx, cy, 13.0, t.accent, 2.0);
        }
    }
    let y = y + 104.0;
    c.text(label, rect(x + 4.0, y, 120.0, 20.0), CAPTION, t.text2, Align::Left);
    c.text(&format!("{}", style.width), rect(x + 130.0, y, 118.0, 20.0), CAPTION, t.text2, Align::Right);
    let track = rect(x, y + 22.0, 252.0, 32.0);
    ui.control(c, t, SLIDER, track, Look::Subtle, "");
    let f = ((style.width - min) / (max - min)).clamp(0.0, 1.0);
    let (left, w, cy) = (track.x + 8.0, track.w - 16.0, track.y + 16.0);
    c.fill_round(rect(left, cy - 2.0, w, 4.0), 2.0, t.text2.alpha(0.5));
    c.fill_round(rect(left, cy - 2.0, w * f, 4.0), 2.0, t.accent);
    c.ellipse(left + w * f, cy, 9.0, 9.0, t.panel);
    c.ring(left + w * f, cy, 9.0, t.border, 1.0);
    c.ellipse(left + w * f, cy, 5.5, 5.5, t.accent);
}

fn flyout(ui: &mut Ui, c: &Canvas, t: &Theme, anchor: Rect, bounds: Rect, w: f32, h: f32) -> Rect {
    let x = (anchor.center().0 - w / 2.0).clamp(bounds.x + 8.0, (bounds.right() - w - 8.0).max(bounds.x + 8.0));
    let r = rect(x, anchor.bottom() + 10.0, w, h);
    c.panel(r, 8.0, t);
    ui.block(r);
    r
}

/// Colours and thickness of the active tool, or "erase all" for the eraser.
pub fn paint_style(ui: &mut Ui, c: &Canvas, t: &Theme, a: &mut Annotator, bounds: Rect) {
    let anchor = ui.rect_of(id_of(a.tool)).unwrap_or_default();
    if a.tool == Tool::Eraser {
        let r = flyout(ui, c, t, anchor, bounds, 200.0, 48.0);
        let label = tr("Erase all markup", "Alle Markups löschen");
        return ui.text_button(c, t, ERASE_ALL, r.inset(6.0), label, Look::Subtle);
    }
    let r = flyout(ui, c, t, anchor, bounds, 280.0, 186.0);
    paint_options(ui, c, t, a, r.x + 14.0, r.y + 14.0);
}

pub fn paint_shapes(ui: &mut Ui, c: &Canvas, t: &Theme, a: &mut Annotator, bounds: Rect) {
    let anchor = ui.rect_of(SHAPES).unwrap_or_default();
    let r = flyout(ui, c, t, anchor, bounds, 280.0, 236.0);
    let kinds = [
        (Tool::Rect, tr("Rectangle", "Rechteck")),
        (Tool::Oval, tr("Oval", "Ellipse")),
        (Tool::Line, tr("Line", "Linie")),
        (Tool::Arrow, tr("Arrow", "Pfeil")),
    ];
    for (i, (tool, tip)) in kinds.into_iter().enumerate() {
        let b = rect(r.x + 14.0 + i as f32 * 44.0, r.y + 10.0, 40.0, 40.0);
        let look = if a.tool == tool { Look::Checked } else { Look::Subtle };
        let fg = ui.control(c, t, SHAPE_RECT + i as u32, b, look, tip);
        let s = b.inset(12.0);
        match tool {
            Tool::Rect => c.stroke_round(s, 1.0, fg, 1.5),
            Tool::Oval => c.ring(s.center().0, s.center().1, 8.0, fg, 1.5),
            _ => {
                c.line((s.x, s.bottom()), (s.right(), s.y), fg, 1.5);
                if tool == Tool::Arrow {
                    c.line((s.right(), s.y), (s.right() - 7.0, s.y), fg, 1.5);
                    c.line((s.right(), s.y), (s.right(), s.y + 7.0), fg, 1.5);
                }
            }
        }
    }
    paint_options(ui, c, t, a, r.x + 14.0, r.y + 62.0);
}

/// Combines WM_CHAR units into text. Control characters other than Enter are dropped.
pub fn char_input(unit: u16) -> Option<String> {
    thread_local!(static HIGH: std::cell::Cell<u16> = const { std::cell::Cell::new(0) });
    match unit {
        0x0d => Some("\n".into()),
        0..0x20 | 0x7f => None,
        0xd800..0xdc00 => {
            HIGH.set(unit);
            None
        }
        0xdc00..0xe000 => String::from_utf16(&[HIGH.take(), unit]).ok(),
        _ => String::from_utf16(&[unit]).ok(),
    }
}
