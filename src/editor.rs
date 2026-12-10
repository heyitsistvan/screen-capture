//! The capture editor: a frozen screenshot on which the user picks an area
//! (drag, or click a window), annotates it, then copies/saves it or records
//! it (as a GIF or an MP4).
//!
//! It's platform-independent: a window shell (Windows or Linux) feeds it input,
//! presents its back buffer and carries out the [`Action`]s it returns; the
//! editor reaches the window only through [`Host`].
//!
//! Rendering: a screen-sized back buffer. A render recomposes only the given
//! rectangles from the dimmed screenshot, the annotated selection and the UI
//! chrome. The annotated selection is cached: `committed` holds finished
//! shapes, `comp` adds the shape being drawn.

use std::cell::Cell;
use std::sync::Arc;

use crate::annotate::{self, Pt, Rgba, Shape, Tool};
use crate::recording::Format;
use crate::text::{self, Fonts};
use crate::ui::{Canvas, Icon};
use crate::util::Rect;

/// What the editor needs from the window it runs in.
pub trait Host {
    /// Repaint this area (editor coordinates) soon.
    fn invalidate(&mut self, r: Rect);
    fn set_cursor(&mut self, c: Cursor);
    /// Call [`Editor::on_timer`] with `id` every `ms` milliseconds until killed.
    fn set_timer(&mut self, id: usize, ms: u32);
    fn kill_timer(&mut self, id: usize);
    /// Keep delivering mouse events while the button is held, even outside.
    fn capture_mouse(&mut self, on: bool);
    fn clipboard_text(&mut self) -> Option<String>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cursor {
    Arrow,
    Cross,
    Hand,
    IBeam,
    Move,
    SizeNS,
    SizeWE,
    SizeNWSE,
    SizeNESW,
    Wait,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
}

/// Key codes for [`Editor::on_key`] (Windows virtual-key values); letters are
/// passed as their uppercase ASCII code.
pub mod key {
    pub const BACKSPACE: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const ENTER: u16 = 0x0D;
    pub const ESCAPE: u16 = 0x1B;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const DELETE: u16 = 0x2E;
}

/// A frozen screenshot and the layout it was taken from, in editor
/// coordinates (the screenshot's top-left is (0, 0)).
pub struct Screen {
    pub w: i32,
    pub h: i32,
    /// Opaque BGRA.
    pub pixels: Vec<u8>,
    pub monitors: Vec<Rect>,
    /// Top-level windows, topmost first, for click-to-select (may be empty).
    pub windows: Vec<Rect>,
    pub mouse: (i32, i32),
    /// Screen position of (0, 0); recorded regions are reported in screen
    /// space.
    pub origin: (i32, i32),
}

impl Screen {
    /// Draws an image into the screenshot with its top-left corner at screen
    /// position `at` (moved inside if it would stick out); returns where it
    /// went, in screenshot coordinates.
    pub fn place(&mut self, at: (i32, i32), w: i32, h: i32, pixels: &[u8]) -> Rect {
        let x = (at.0 - self.origin.0).clamp(0, (self.w - w).max(0));
        let y = (at.1 - self.origin.1).clamp(0, (self.h - h).max(0));
        let r = Rect::xywh(x, y, w, h).intersect(&Rect::new(0, 0, self.w, self.h));
        let n = r.w() as usize * 4;
        for row in 0..r.h() {
            let s = (row * w) as usize * 4;
            let d = (((r.t + row) * self.w + r.l) * 4) as usize;
            self.pixels[d..d + n].copy_from_slice(&pixels[s..s + n]);
        }
        r
    }
}

/// What the editor hands over when the user starts a recording.
pub struct RecordRequest {
    /// Area to record, in screen coordinates.
    pub region: Rect,
    /// Annotations to burn into every frame, relative to the region.
    pub shapes: Vec<Shape>,
    pub format: Format,
}

const ACCENT: Rgba = Rgba(10, 132, 255, 255);
const WHITE: Rgba = Rgba(255, 255, 255, 255);
const BAR_BG: Rgba = Rgba(30, 31, 34, 242);
const ICON_FG: Rgba = Rgba(230, 232, 236, 255);
const ICON_DIM: Rgba = Rgba(100, 103, 110, 255);
const HOVER_BG: Rgba = Rgba(255, 255, 255, 30);
const LABEL_BG: Rgba = Rgba(20, 20, 22, 225);
const LABEL_FG: Rgba = Rgba(240, 240, 242, 255);

pub const PALETTE: [Rgba; 11] = [
    Rgba(255, 59, 48, 255),   // red
    Rgba(255, 149, 0, 255),   // orange
    Rgba(255, 214, 10, 255),  // yellow
    Rgba(52, 199, 89, 255),   // green
    Rgba(0, 199, 190, 255),   // teal
    Rgba(10, 132, 255, 255),  // blue
    Rgba(175, 82, 222, 255),  // purple
    Rgba(255, 45, 85, 255),   // pink
    Rgba(255, 255, 255, 255), // white
    Rgba(142, 142, 147, 255), // gray
    Rgba(0, 0, 0, 255),       // black
];

const TOOLS: [(Tool, Icon, &str, u8); 9] = [
    (Tool::Pen, Icon::Pen, "Pen (P)", b'P'),
    (Tool::Line, Icon::Line, "Line (L)", b'L'),
    (Tool::Arrow, Icon::Arrow, "Arrow (A)", b'A'),
    (Tool::Rect, Icon::Rect, "Rectangle (R)", b'R'),
    (Tool::Ellipse, Icon::Ellipse, "Ellipse (E)", b'E'),
    (Tool::Marker, Icon::Marker, "Marker (M)", b'M'),
    (Tool::Text, Icon::Text, "Text (T)", b'T'),
    (Tool::Step, Icon::Step, "Step number (N)", b'N'),
    (Tool::Pixelate, Icon::Pixelate, "Pixelate (X)", b'X'),
];

const TIMER_CARET: usize = 1;
const TIMER_FLASH: usize = 2;
/// Hides a drawing's × a moment after the pointer left it.
const TIMER_REMOVE: usize = 3;
/// How long a drawing's × stays after the pointer left it: time to reach it
/// (live, clicks between the drawing and its × go to the windows underneath).
const REMOVE_LINGER_MS: u32 = 900;
const MAG_CELLS: i32 = 15;

/// Settings that carry over between captures. Sizes are in 96-DPI pixels.
#[derive(Clone, Copy)]
struct Prefs {
    color: Rgba,
    stroke: f32,
    marker: f32,
    text: f32,
    pixel: f32,
    /// Diameter of step numbers.
    step: f32,
    /// Halo around new drawings.
    outline: OutlineMode,
    /// The mode the O key switches back to after turning the outline off.
    outline_on: OutlineMode,
    outline_custom: Rgba,
    /// What recordings are saved as (Tab switches it).
    format: Format,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OutlineMode {
    Off,
    /// Black or white, whichever stands out (see `annotate::auto_outline`).
    Auto,
    White,
    Black,
    Custom,
}

const OUTLINE_MODES: [OutlineMode; 5] =
    [OutlineMode::Off, OutlineMode::Auto, OutlineMode::White, OutlineMode::Black, OutlineMode::Custom];

/// Which size the wheel and the palette's size row change: the current
/// tool's (stroke width for lines and shapes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SizeKind {
    Stroke,
    Marker,
    Text,
    Step,
    Pixel,
}

/// How many sizes the palette offers.
const SIZE_PRESETS: usize = 5;

impl SizeKind {
    /// Smallest, largest, and one wheel notch (96-DPI pixels).
    fn range(self) -> (f32, f32, f32) {
        match self {
            SizeKind::Stroke => (1.0, 40.0, 1.0),
            SizeKind::Marker => (4.0, 80.0, 2.0),
            SizeKind::Text => (8.0, 120.0, 2.0),
            SizeKind::Step => (16.0, 80.0, 2.0),
            SizeKind::Pixel => (3.0, 60.0, 1.0),
        }
    }

    /// The sizes in the palette, thin to thick (each kind's default among
    /// them).
    fn presets(self) -> [f32; SIZE_PRESETS] {
        match self {
            SizeKind::Stroke => [2.0, 3.0, 5.0, 8.0, 12.0],
            SizeKind::Marker => [8.0, 16.0, 24.0, 32.0, 48.0],
            SizeKind::Text => [14.0, 20.0, 28.0, 40.0, 60.0],
            SizeKind::Step => [20.0, 28.0, 36.0, 48.0, 64.0],
            SizeKind::Pixel => [5.0, 10.0, 15.0, 24.0, 36.0],
        }
    }

    /// The size row's label.
    fn label(self) -> &'static str {
        match self {
            SizeKind::Stroke => "Stroke width",
            SizeKind::Marker => "Marker width",
            SizeKind::Text => "Text size",
            SizeKind::Step => "Step size",
            SizeKind::Pixel => "Block size",
        }
    }
}

/// The outline setting as stored in settings.ini.
pub fn outline_setting() -> String {
    let p = PREFS.with(|p| p.get());
    match p.outline {
        OutlineMode::Off => "off".into(),
        OutlineMode::Auto => "auto".into(),
        OutlineMode::White => "white".into(),
        OutlineMode::Black => "black".into(),
        OutlineMode::Custom => {
            let c = p.outline_custom;
            format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
        }
    }
}

pub fn apply_outline_setting(s: &str) {
    let mut p = PREFS.with(|p| p.get());
    p.outline = match s.trim().to_ascii_lowercase().as_str() {
        "off" => OutlineMode::Off,
        "white" => OutlineMode::White,
        "black" => OutlineMode::Black,
        hex if hex.len() == 7 && hex.starts_with('#') => match u32::from_str_radix(&hex[1..], 16) {
            Ok(v) => {
                p.outline_custom = Rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, 255);
                OutlineMode::Custom
            }
            Err(_) => OutlineMode::Auto,
        },
        _ => OutlineMode::Auto,
    };
    if p.outline != OutlineMode::Off {
        p.outline_on = p.outline;
    }
    PREFS.with(|c| c.set(p));
}

/// The recording format, as last chosen (in the editor or the tray menu).
pub fn record_format() -> Format {
    PREFS.with(|p| p.get().format)
}

pub fn set_record_format(format: Format) {
    PREFS.with(|c| c.set(Prefs { format, ..c.get() }));
}

thread_local! {
    static PREFS: Cell<Prefs> = const {
        Cell::new(Prefs {
            color: PALETTE[0],
            stroke: 3.0,
            marker: 16.0,
            text: 20.0,
            pixel: 10.0,
            step: 28.0,
            outline: OutlineMode::Auto,
            outline_on: OutlineMode::Auto,
            outline_custom: Rgba(255, 214, 10, 255),
            format: Format::Gif,
        })
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Tool(Tool),
    Color,
    Undo,
    Redo,
    Record(Format),
    Pin,
    Copy,
    Save,
    Close,
    /// Removes every drawing (live only).
    Clear,
    Swatch(usize),
    Custom,
    /// One of the palette's sizes for the current tool, thin to thick.
    Size(usize),
    Outline(OutlineMode),
}

impl Btn {
    fn tooltip(self) -> Option<&'static str> {
        Some(match self {
            Btn::Tool(t) => TOOLS.iter().find(|x| x.0 == t)?.2,
            Btn::Color => "Color, size and outline",
            Btn::Undo => "Undo (Ctrl+Z)",
            Btn::Redo => "Redo (Ctrl+Y)",
            Btn::Record(Format::Gif) => "Record a GIF of this area (G)   ·   Tab switches to MP4",
            Btn::Record(Format::Mp4) => "Record an MP4 of this area (G)   ·   Tab switches to GIF",
            Btn::Pin => "Pin to the screen, to compare (Ctrl+P)",
            Btn::Copy => "Copy to clipboard (Ctrl+C)   ·   Ctrl+Shift+C copies a base64 data URL",
            Btn::Save => "Save as PNG (Ctrl+S)",
            Btn::Close => "Close (Esc)",
            Btn::Clear => "Clear all drawings",
            Btn::Custom => "Custom color…",
            Btn::Outline(OutlineMode::Off) => "No outline (O)",
            Btn::Outline(OutlineMode::Auto) => "Automatic outline: black or white, whichever stands out (O)",
            Btn::Outline(OutlineMode::White) => "White outline",
            Btn::Outline(OutlineMode::Black) => "Black outline",
            Btn::Outline(OutlineMode::Custom) => "Custom outline color",
            Btn::Swatch(_) | Btn::Size(_) => return None,
        })
    }

    fn icon(self) -> Option<Icon> {
        Some(match self {
            Btn::Tool(t) => TOOLS.iter().find(|x| x.0 == t)?.1,
            Btn::Undo => Icon::Undo,
            Btn::Redo => Icon::Redo,
            Btn::Record(f) => Icon::Record(f),
            Btn::Pin => Icon::Pin,
            Btn::Copy => Icon::Copy,
            Btn::Save => Icon::Save,
            Btn::Close => Icon::Close,
            Btn::Clear => Icon::Trash,
            Btn::Custom => Icon::Plus,
            Btn::Color | Btn::Swatch(_) | Btn::Size(_) | Btn::Outline(_) => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bar {
    V,
    H,
    P,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Handle {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

#[derive(Clone, Copy)]
enum Drag {
    None,
    /// Mouse is down but hasn't moved far enough to start a selection.
    Pending,
    NewSel { ax: i32, ay: i32 },
    Move { orig: Rect, sx: i32, sy: i32 },
    /// Dragging a placed drawing by (`dx`, `dy`) so far; a click without
    /// moving edits a text instead.
    MoveShape { index: usize, sx: i32, sy: i32, dx: i32, dy: i32, moved: bool },
    /// Dragging the text being typed.
    MoveEdit { sx: i32, sy: i32, orig: Pt },
    Resize { h: Handle, orig: Rect, sx: i32, sy: i32 },
    Draw,
    Button(Btn),
    /// Pressing the × of drawing `index`.
    Remove(usize),
    /// Live: dragging the toolbar by its background, from `orig`.
    MoveBar { sx: i32, sy: i32, orig: (i32, i32) },
}

struct TextEdit {
    pos: Pt,
    text: String,
    /// Where typing goes: a byte offset into `text`, on a char boundary.
    caret: usize,
    color: Rgba,
    size: f32,
    /// When re-editing a placed text: its index in `shapes` and how it was.
    original: Option<(usize, Shape)>,
}

impl TextEdit {
    /// Byte offsets of the start and end of the caret's line.
    fn line_bounds(&self) -> (usize, usize) {
        let start = self.text[..self.caret].rfind('\n').map_or(0, |i| i + 1);
        let end = self.text[self.caret..].find('\n').map_or(self.text.len(), |i| self.caret + i);
        (start, end)
    }

    fn insert(&mut self, s: &str) {
        self.text.insert_str(self.caret, s);
        self.caret += s.len();
    }

    fn backspace(&mut self) {
        if let Some(c) = self.text[..self.caret].chars().next_back() {
            self.caret -= c.len_utf8();
            self.text.remove(self.caret);
        }
    }

    fn delete(&mut self) {
        if self.caret < self.text.len() {
            self.text.remove(self.caret);
        }
    }

    /// One character left, or with `word` to the start of a word.
    fn left(&mut self, word: bool) {
        let before = |e: &Self| e.text[..e.caret].chars().next_back();
        if !word {
            if let Some(c) = before(self) {
                self.caret -= c.len_utf8();
            }
            return;
        }
        while let Some(c) = before(self).filter(|c| c.is_whitespace()) {
            self.caret -= c.len_utf8();
        }
        while let Some(c) = before(self).filter(|c| !c.is_whitespace()) {
            self.caret -= c.len_utf8();
        }
    }

    /// One character right, or with `word` to the start of the next word.
    fn right(&mut self, word: bool) {
        let after = |e: &Self| e.text[e.caret..].chars().next();
        if !word {
            if let Some(c) = after(self) {
                self.caret += c.len_utf8();
            }
            return;
        }
        while let Some(c) = after(self).filter(|c| !c.is_whitespace()) {
            self.caret += c.len_utf8();
        }
        while let Some(c) = after(self).filter(|c| c.is_whitespace()) {
            self.caret += c.len_utf8();
        }
    }

    /// To the line above or below, keeping the caret's x; past the first or
    /// last line, to the start or end of the text.
    fn vertical(&mut self, down: bool, font: &fontdue::Font) {
        let (start, end) = self.line_bounds();
        let x = text::line_width(font, &self.text[start..self.caret], self.size);
        let (from, to) = if down {
            if end == self.text.len() {
                self.caret = end;
                return;
            }
            let from = end + 1;
            (from, self.text[from..].find('\n').map_or(self.text.len(), |i| from + i))
        } else {
            if start == 0 {
                self.caret = 0;
                return;
            }
            let to = start - 1;
            (self.text[..to].rfind('\n').map_or(0, |i| i + 1), to)
        };
        self.caret = from + text::offset_at(font, &self.text[from..to], self.size, x);
    }

    /// To the start of the line, or with `all` of the text.
    fn home(&mut self, all: bool) {
        self.caret = if all { 0 } else { self.line_bounds().0 };
    }

    /// To the end of the line, or with `all` of the text.
    fn end(&mut self, all: bool) {
        self.caret = if all { self.text.len() } else { self.line_bounds().1 };
    }

    /// To the character boundary nearest `(dx, dy)`, relative to `pos`.
    fn place(&mut self, dx: f32, dy: f32, font: &fontdue::Font) {
        let (_, lh) = text::line_metrics(font, self.size);
        let lines = self.text.split('\n').count();
        let row = ((dy / lh).floor().max(0.0) as usize).min(lines - 1);
        let start: usize = self.text.split('\n').take(row).map(|l| l.len() + 1).sum();
        let line = self.text[start..].split('\n').next().unwrap_or("");
        self.caret = start + text::offset_at(font, line, self.size, dx);
    }
}

/// What a capture is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Select an area to copy, save or pin (PrtSc).
    Capture,
    /// Select an area and it's pinned to the screen right away (Ctrl+PrtSc);
    /// the pin can be edited later.
    Pin,
    /// Editing a pinned capture: finishing updates the pin.
    EditPin,
    /// Select an area to record, as a GIF or an MP4 (Shift+PrtSc).
    Record,
    /// Drawing on an area while it's being recorded. The window is
    /// see-through (the live screen shows, not a screenshot), the area is
    /// set with [`Editor::preset`] and fixed, and only the drawing toolbar
    /// shows: nothing finishes or closes here, the recording bar does that.
    /// The shell passes [`Editor::live_layer`] on to the recording.
    #[cfg_attr(not(windows), allow(dead_code))] // only the Windows shell draws on recordings so far
    Live,
}

/// Things the window shell does after an input handler returns, because they
/// run modal dialogs, touch the clipboard or close the window.
pub enum Action {
    Close,
    Copy,
    /// Copy the image as text, a `data:image/png;base64,…` URL; otherwise
    /// the same as [`Action::Copy`].
    CopyDataUrl,
    Save,
    /// Copy the image and keep it on screen in a floating window.
    Pin,
    /// Record the area (in the format of [`Editor::record_request`]).
    Record,
    ChooseColor,
    ChooseOutlineColor,
    CopyColor,
}

struct Layout {
    vbar: Rect,
    hbar: Rect,
    palette: Option<Rect>,
    buttons: Vec<(Btn, Rect, Bar)>,
    seps: Vec<Rect>,
}

/// Independently invalidated regions of the scene.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Sel,
    Bars,
    Hover,
    Hint,
    Mag,
    Flash,
    /// The × on the drawing under the cursor.
    Remove,
}

pub struct Editor {
    host: Box<dyn Host>,
    /// Selecting the area starts recording it.
    record_mode: bool,
    /// Selecting the area pins it right away.
    instant_pin: bool,
    /// Finishing (Enter, double-click, Ctrl+C) pins instead of just copying.
    finish_pins: bool,
    /// Drawing on a recording in progress ([`Mode::Live`]).
    live: bool,
    /// Live: pixels of the screen under (part of) the area, from the shell,
    /// which pixelate and the automatic outline work from, and where they
    /// are.
    backdrop: Vec<u8>,
    backdrop_at: Rect,
    /// Live: where the user dragged the toolbar to (its top-left), if they
    /// did.
    bar_at: Option<(i32, i32)>,
    /// Live: whether the area was last painted catching the mouse.
    painted_catching: bool,
    /// Live: where the shape being drawn and the text being typed were last
    /// painted, to repaint only around them.
    painted_bounds: Option<Rect>,
    /// Live: the recording bar, which the toolbar keeps clear of.
    avoid: Option<Rect>,
    /// Screen position of the window's (0, 0).
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    shot: Vec<u8>,
    dim: Vec<u8>,
    back: Vec<u8>,
    fonts: Arc<Fonts>,
    scale: f32,
    monitors: Vec<Rect>,
    windows: Vec<Rect>,
    sel: Option<Rect>,
    drag: Drag,
    down: (i32, i32),
    mouse: (i32, i32),
    hover_win: Option<Rect>,
    hover_btn: Option<Btn>,
    tool: Option<Tool>,
    prefs: Prefs,
    shapes: Vec<Shape>,
    /// Undo/redo snapshots of `shapes`.
    history: Vec<Vec<Shape>>,
    future: Vec<Vec<Shape>>,
    current: Option<Shape>,
    edit: Option<TextEdit>,
    caret_on: bool,
    committed: Vec<u8>,
    committed_ok: bool,
    comp: Vec<u8>,
    comp_ok: bool,
    palette_open: bool,
    flash: Option<String>,
    last_parts: Vec<(Part, Rect)>,
    /// The drawing whose × shows (the one under the cursor, or just left).
    remove_for: Option<usize>,
    /// The pointer left that drawing and its ×; it hides when TIMER_REMOVE
    /// fires.
    remove_linger: bool,
}

/// Copies rectangle `r` (destination coordinates) from `src`, whose pixel
/// (0, 0) sits at `(sx0, sy0)` in destination coordinates.
fn blit(src: &[u8], src_w: i32, sx0: i32, sy0: i32, dst: &mut [u8], dst_w: i32, r: Rect) {
    let n = r.w() as usize * 4;
    for y in r.t..r.b {
        let s = (((y - sy0) * src_w + (r.l - sx0)) * 4) as usize;
        let d = ((y * dst_w + r.l) * 4) as usize;
        dst[d..d + n].copy_from_slice(&src[s..s + n]);
    }
}

/// Sets every pixel of rectangle `r` to the BGRA word `px`.
fn fill_rect(buf: &mut [u8], w: i32, r: Rect, px: u32) {
    let bytes = px.to_le_bytes();
    for y in r.t..r.b {
        let i = ((y * w + r.l) * 4) as usize;
        for p in buf[i..i + r.w() as usize * 4].chunks_exact_mut(4) {
            p.copy_from_slice(&bytes);
        }
    }
}

/// Makes the fully transparent pixels of `r` the faintest black (alpha 1).
/// Windows lets clicks through a layered window where it's fully transparent;
/// this keeps them while staying invisible.
fn catch_mouse(buf: &mut [u8], w: i32, r: Rect) {
    for y in r.t..r.b {
        let i = ((y * w + r.l) * 4) as usize;
        for p in buf[i..i + r.w() as usize * 4].chunks_exact_mut(4) {
            if p[3] == 0 {
                p.copy_from_slice(&[0, 0, 0, 1]);
            }
        }
    }
}

/// Outline of thickness `t` drawn inside `r`.
fn frame_px(cv: &mut Canvas, r: Rect, t: i32, c: Rgba) {
    cv.fill_px(Rect::new(r.l, r.t, r.r, r.t + t), c);
    cv.fill_px(Rect::new(r.l, r.b - t, r.r, r.b), c);
    cv.fill_px(Rect::new(r.l, r.t + t, r.l + t, r.b - t), c);
    cv.fill_px(Rect::new(r.r - t, r.t + t, r.r, r.b - t), c);
}

/// Whether two text shapes have the same content, placement and look.
fn same_text(a: &Shape, b: &Shape) -> bool {
    match (a, b) {
        (
            Shape::Text { pos: p1, text: t1, color: c1, size: s1, .. },
            Shape::Text { pos: p2, text: t2, color: c2, size: s2, .. },
        ) => p1 == p2 && t1 == t2 && c1 == c2 && s1 == s2,
        _ => false,
    }
}

impl Editor {
    pub fn new(host: Box<dyn Host>, screen: Screen, fonts: Arc<Fonts>, mode: Mode, scale: f32) -> Box<Editor> {
        let Screen { w, h, pixels: shot, monitors, windows, mouse, origin } = screen;
        let live = mode == Mode::Live;
        // Live there's no screenshot: the window is transparent.
        let mut dim = if live { Vec::new() } else { shot.clone() };
        for p in dim.chunks_exact_mut(4) {
            p[0] >>= 1;
            p[1] >>= 1;
            p[2] >>= 1;
        }
        let mut ed = Box::new(Editor {
            host,
            record_mode: mode == Mode::Record,
            instant_pin: mode == Mode::Pin,
            finish_pins: mode == Mode::EditPin,
            live,
            backdrop: Vec::new(),
            backdrop_at: Rect::default(),
            bar_at: None,
            painted_catching: false,
            painted_bounds: None,
            avoid: None,
            ox: origin.0,
            oy: origin.1,
            w,
            h,
            shot,
            dim,
            back: vec![0; w as usize * h as usize * 4],
            fonts,
            scale,
            monitors,
            windows,
            sel: None,
            drag: Drag::None,
            down: (0, 0),
            mouse: (mouse.0.clamp(0, w - 1), mouse.1.clamp(0, h - 1)),
            hover_win: None,
            hover_btn: None,
            tool: None,
            prefs: PREFS.with(|c| c.get()),
            shapes: Vec::new(),
            history: Vec::new(),
            future: Vec::new(),
            current: None,
            edit: None,
            caret_on: true,
            committed: Vec::new(),
            committed_ok: false,
            comp: Vec::new(),
            comp_ok: false,
            palette_open: false,
            flash: None,
            last_parts: Vec::new(),
            remove_for: None,
            remove_linger: false,
        });
        ed.hover_win = ed.window_at(ed.mouse.0, ed.mouse.1);
        ed.last_parts = ed.scene_parts();
        ed
    }

    /// The composed frame (BGRA, `width` x `height`), valid for the
    /// rectangles last passed to [`Editor::render`].
    pub fn back(&self) -> &[u8] {
        &self.back
    }

    pub fn size(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    pub fn color(&self) -> Rgba {
        self.prefs.color
    }

    pub fn outline_custom(&self) -> Rgba {
        self.prefs.outline_custom
    }

    /// Makes `c` the custom outline color and switches to it.
    pub fn set_custom_outline(&mut self, c: Rgba) {
        self.prefs.outline_custom = c;
        self.set_outline(OutlineMode::Custom);
    }


    // ----- geometry helpers -------------------------------------------------

    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    fn pxf(&self, v: f32) -> f32 {
        v * self.scale
    }

    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    fn monitor_at(&self, x: i32, y: i32) -> Rect {
        self.monitors.iter().copied().find(|m| m.contains(x, y)).unwrap_or_else(|| self.bounds())
    }

    fn monitor_for(&self, r: &Rect) -> Rect {
        self.monitors
            .iter()
            .copied()
            .max_by_key(|m| m.intersect(r).area())
            .filter(|m| m.intersect(r).area() > 0)
            .unwrap_or_else(|| {
                let (cx, cy) = r.center();
                self.monitor_at(cx, cy)
            })
    }

    /// The window (or monitor, over the desktop) under a point.
    fn window_at(&self, x: i32, y: i32) -> Option<Rect> {
        let r = self
            .windows
            .iter()
            .copied()
            .find(|r| r.contains(x, y))
            .or_else(|| self.monitors.iter().copied().find(|m| m.contains(x, y)))?
            .intersect(&self.bounds());
        (!r.is_empty()).then_some(r)
    }

    fn hover_rect(&self) -> Option<Rect> {
        if self.sel.is_none() && matches!(self.drag, Drag::None | Drag::Pending) {
            self.hover_win
        } else {
            None
        }
    }

    fn set_sel(&mut self, r: Option<Rect>) {
        if self.sel != r {
            self.sel = r;
            self.committed_ok = false;
            self.comp_ok = false;
        }
    }

    fn handle_size(&self) -> i32 {
        self.px(7.0).max(5) | 1
    }

    fn hit_handle(&self, x: i32, y: i32) -> Option<Handle> {
        if self.live {
            return None; // the recorded area is fixed
        }
        let s = self.sel?;
        let tol = self.px(6.0).max(4);
        let (cx, cy) = s.center();
        let pts = [
            (Handle::NW, s.l, s.t),
            (Handle::NE, s.r, s.t),
            (Handle::SW, s.l, s.b),
            (Handle::SE, s.r, s.b),
            (Handle::N, cx, s.t),
            (Handle::S, cx, s.b),
            (Handle::W, s.l, cy),
            (Handle::E, s.r, cy),
        ];
        for (h, px, py) in pts {
            if (x - px).abs() <= tol && (y - py).abs() <= tol {
                return Some(h);
            }
        }
        if self.tool.is_none() {
            // Without a drawing tool the whole edge is grabbable.
            let e = self.px(4.0).max(3);
            if y >= s.t - e && y <= s.b + e {
                if (x - s.l).abs() <= e {
                    return Some(Handle::W);
                }
                if (x - s.r).abs() <= e {
                    return Some(Handle::E);
                }
            }
            if x >= s.l - e && x <= s.r + e {
                if (y - s.t).abs() <= e {
                    return Some(Handle::N);
                }
                if (y - s.b).abs() <= e {
                    return Some(Handle::S);
                }
            }
        }
        None
    }

    // ----- layout -----------------------------------------------------------

    fn layout(&self) -> Option<Layout> {
        let sel = self.sel?;
        if self.select_only() || matches!(self.drag, Drag::NewSel { .. }) {
            return None;
        }
        let b = self.px(34.0);
        let p = self.px(4.0);
        let gap = self.px(8.0);
        let sep = self.px(9.0);
        let mon = self.monitor_for(&sel);

        let mut vitems: Vec<Option<Btn>> = TOOLS.iter().map(|t| Some(Btn::Tool(t.0))).collect();
        vitems.extend([None, Some(Btn::Color), None, Some(Btn::Undo), Some(Btn::Redo)]);
        if self.live {
            vitems.push(Some(Btn::Clear));
        }
        let nb = vitems.iter().filter(|i| i.is_some()).count() as i32;
        let ns = vitems.len() as i32 - nb;
        let (vw, vh) = (b + 2 * p, 2 * p + nb * b + ns * sep);
        let vx = if sel.r + gap + vw <= mon.r {
            sel.r + gap
        } else if sel.l - gap - vw >= mon.l {
            sel.l - gap - vw
        } else {
            sel.r - gap - vw
        };
        let mut vx = vx;
        let mut vy = (sel.b - vh).min(mon.b - vh).max(mon.t);
        if let Some(avoid) = self.avoid {
            // Live, the recording bar may sit there (both inside a full-screen
            // area): go to the top instead, or else above the bar.
            let clamp = |y: i32| y.min(mon.b - vh).max(mon.t);
            if !Rect::xywh(vx, vy, vw, vh).intersect(&avoid).is_empty() {
                vy = clamp(sel.t);
                if !Rect::xywh(vx, vy, vw, vh).intersect(&avoid).is_empty() {
                    vy = clamp(avoid.t - gap - vh);
                }
            }
        }
        if let Some((x, y)) = self.bar_at {
            (vx, vy) = (x.clamp(0, (self.w - vw).max(0)), y.clamp(0, (self.h - vh).max(0)));
        }
        let vbar = Rect::xywh(vx, vy, vw, vh);

        // Live, the recording bar stands in for the actions.
        let rec = Btn::Record(self.prefs.format);
        let hitems: &[Option<Btn>] = if self.live {
            &[]
        } else {
            &[Some(rec), None, Some(Btn::Pin), Some(Btn::Copy), Some(Btn::Save), None, Some(Btn::Close)]
        };
        let hbar = if self.live {
            Rect::default()
        } else {
            let hb = hitems.iter().filter(|i| i.is_some()).count() as i32;
            let (hw, hh) = (2 * p + hb * b + (hitems.len() as i32 - hb) * sep, b + 2 * p);
            let hy = if sel.b + gap + hh <= mon.b {
                sel.b + gap
            } else if sel.t - gap - hh >= mon.t {
                sel.t - gap - hh
            } else {
                sel.b - gap - hh
            };
            let mut hx = (sel.r - hw).min(mon.r - hw).max(mon.l);
            if !Rect::xywh(hx, hy, hw, hh).intersect(&vbar).is_empty() {
                hx = if vbar.l - gap - hw >= mon.l { vbar.l - gap - hw } else { vbar.r + gap };
            }
            Rect::xywh(hx, hy, hw, hh)
        };

        let mut buttons = Vec::new();
        let mut seps = Vec::new();
        let mut y = vbar.t + p;
        for it in vitems {
            match it {
                Some(btn) => {
                    buttons.push((btn, Rect::xywh(vbar.l + p, y, b, b), Bar::V));
                    y += b;
                }
                None => {
                    seps.push(Rect::xywh(vbar.l + p + self.px(6.0), y + sep / 2, b - self.px(12.0), 1));
                    y += sep;
                }
            }
        }
        let mut x = hbar.l + p;
        for &it in hitems {
            match it {
                Some(btn) => {
                    buttons.push((btn, Rect::xywh(x, hbar.t + p, b, b), Bar::H));
                    x += b;
                }
                None => {
                    seps.push(Rect::xywh(x + sep / 2, hbar.t + p + self.px(6.0), 1, b - self.px(12.0)));
                    x += sep;
                }
            }
        }

        let mut palette = None;
        if self.palette_open {
            let cb = buttons.iter().find(|(b, ..)| *b == Btn::Color).map(|x| x.1).unwrap_or(vbar);
            let cell = self.px(28.0);
            let pad = self.px(6.0);
            let (cols, rows) = (4, 3);
            // Below the colors: a labelled row of sizes, then one of outline
            // modes.
            let (label_h, mode_h) = (self.px(22.0), self.px(28.0));
            let (pw, ph) = (2 * pad + cols * cell, 2 * pad + rows * cell + 2 * (label_h + mode_h));
            let right = vbar.r + self.px(6.0);
            let left = vbar.l - self.px(6.0) - pw;
            let px = if right + pw <= mon.r { right } else { left };
            let py = (cb.t + b / 2 - ph / 2).min(mon.b - ph).max(mon.t);
            let pr = Rect::xywh(px, py, pw, ph);
            for i in 0..(cols * rows) {
                let btn = if (i as usize) < PALETTE.len() { Btn::Swatch(i as usize) } else { Btn::Custom };
                let r = Rect::xywh(pr.l + pad + (i % cols) * cell, pr.t + pad + (i / cols) * cell, cell, cell);
                buttons.push((btn, r, Bar::P));
            }
            let size_w = cols * cell / SIZE_PRESETS as i32;
            let size_y = pr.t + pad + rows * cell + label_h;
            for i in 0..SIZE_PRESETS {
                let r = Rect::xywh(pr.l + pad + i as i32 * size_w, size_y, size_w, mode_h);
                buttons.push((Btn::Size(i), r, Bar::P));
            }
            let mode_w = cols * cell / OUTLINE_MODES.len() as i32;
            let mode_y = size_y + mode_h + label_h;
            for (i, m) in OUTLINE_MODES.iter().enumerate() {
                let r = Rect::xywh(pr.l + pad + i as i32 * mode_w, mode_y, mode_w, mode_h);
                buttons.push((Btn::Outline(*m), r, Bar::P));
            }
            palette = Some(pr);
        }
        Some(Layout { vbar, hbar, palette, buttons, seps })
    }

    fn hit_button(&self, x: i32, y: i32) -> Option<Btn> {
        let lay = self.layout()?;
        // Palette entries were pushed last and sit on top.
        lay.buttons.iter().rev().find(|(_, r, _)| r.contains(x, y)).map(|(b, ..)| *b)
    }

    fn on_ui(&self, x: i32, y: i32) -> bool {
        self.layout().is_some_and(|l| {
            l.vbar.contains(x, y) || l.hbar.contains(x, y) || l.palette.is_some_and(|p| p.contains(x, y))
        })
    }

    /// Live: whether a point is on the toolbar's background, which drags it
    /// (it can be in the way: over a full-screen area it sits inside).
    fn on_bar_background(&self, x: i32, y: i32) -> bool {
        self.live && self.layout().is_some_and(|l| l.vbar.contains(x, y)) && self.hit_button(x, y).is_none()
    }

    fn label_rect(&self, text: &str, fpx: f32) -> (i32, i32) {
        let tw = text::line_width(&self.fonts.ui, text, fpx);
        let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
        (tw.ceil() as i32 + self.px(14.0), lh.ceil() as i32 + self.px(6.0))
    }

    fn size_label(&self, r: Rect) -> (Rect, String) {
        let text = format!("{} × {}", r.w(), r.h());
        let (pw, ph) = self.label_rect(&text, self.pxf(12.0));
        let mon = self.monitor_for(&r);
        let mut x = r.l;
        let mut y = r.t - ph - self.px(6.0);
        if y < mon.t {
            x = r.l + self.px(6.0);
            y = r.t + self.px(6.0);
        }
        (Rect::xywh(x.min(mon.r - pw).max(mon.l), y, pw, ph), text)
    }

    fn tooltip(&self, lay: &Layout) -> Option<(Rect, &'static str)> {
        if !matches!(self.drag, Drag::None) {
            return None;
        }
        let btn = self.hover_btn?;
        let text = btn.tooltip()?;
        let (_, r, bar) = *lay.buttons.iter().find(|(b, ..)| *b == btn)?;
        let (pw, ph) = self.label_rect(text, self.pxf(12.0));
        let mon = self.monitor_for(&r);
        let gap = self.px(8.0);
        let (cx, cy) = r.center();
        let (x, y) = match bar {
            Bar::V => {
                let x = if lay.vbar.l - gap - pw >= mon.l { lay.vbar.l - gap - pw } else { lay.vbar.r + gap };
                (x, cy - ph / 2)
            }
            Bar::H | Bar::P => {
                let top = if bar == Bar::H { lay.hbar.t } else { r.t };
                let y = if top - gap - ph >= mon.t { top - gap - ph } else { r.b + gap };
                (cx - pw / 2, y)
            }
        };
        let x = x.min(mon.r - pw).max(mon.l);
        let y = y.min(mon.b - ph).max(mon.t);
        Some((Rect::xywh(x, y, pw, ph), text))
    }

    fn hint(&self) -> Option<(Rect, &'static str)> {
        if self.sel.is_some() || !matches!(self.drag, Drag::None | Drag::Pending) {
            return None;
        }
        // Without window positions (Wayland), a click selects the screen.
        let text = match (self.record_mode, self.instant_pin, self.windows.is_empty()) {
            (true, _, false) => match self.prefs.format {
                Format::Gif => "Record a GIF: drag to select an area, or click a window   ·   Tab switches to MP4   ·   Esc to cancel",
                Format::Mp4 => "Record an MP4: drag to select an area, or click a window   ·   Tab switches to GIF   ·   Esc to cancel",
            },
            (true, _, true) => match self.prefs.format {
                Format::Gif => {
                    "Record a GIF: drag to select an area, or click for the whole screen   ·   Tab switches to MP4   ·   Esc to cancel"
                }
                Format::Mp4 => {
                    "Record an MP4: drag to select an area, or click for the whole screen   ·   Tab switches to GIF   ·   Esc to cancel"
                }
            },
            (false, true, false) => "Pin to the screen: drag to select an area, or click a window   ·   Esc to cancel",
            (false, true, true) => {
                "Pin to the screen: drag to select an area, or click for the whole screen   ·   Esc to cancel"
            }
            (false, false, false) => {
                "Drag to select an area, or click a window   ·   C copies the color under the cursor   ·   Esc to cancel"
            }
            (false, false, true) => {
                "Drag to select an area, or click for the whole screen   ·   C copies the color under the cursor   ·   Esc to cancel"
            }
        };
        let (pw, ph) = self.label_rect(text, self.pxf(13.0));
        let (pw, ph) = (pw + self.px(10.0), ph + self.px(8.0));
        let (mx, my) = self.mouse;
        let mon = self.monitor_at(mx, my);
        let x = mon.l + (mon.w() - pw) / 2;
        let mut y = mon.t + self.px(28.0);
        if Rect::xywh(x, y, pw, ph).inflate(self.px(40.0)).contains(mx, my) {
            y = mon.b - self.px(28.0) - ph; // keep out of the cursor's way
        }
        Some((Rect::xywh(x, y, pw, ph), text))
    }

    fn show_magnifier(&self) -> bool {
        if self.live {
            return false;
        }
        match self.drag {
            Drag::NewSel { .. } | Drag::Resize { .. } => true,
            Drag::None | Drag::Pending => self.sel.is_none(),
            _ => false,
        }
    }

    fn magnifier_rect(&self) -> Option<Rect> {
        if !self.show_magnifier() {
            return None;
        }
        let cell = self.px(8.0).max(5);
        let size = MAG_CELLS * cell;
        let total_h = size + self.px(42.0);
        let (mx, my) = self.mouse;
        let off = self.px(24.0);
        let mon = self.monitor_at(mx, my);
        let mut x = mx + off;
        if x + size > mon.r {
            x = mx - off - size;
        }
        let mut y = my + off;
        if y + total_h > mon.b {
            y = my - off - total_h;
        }
        Some(Rect::xywh(x, y, size, total_h))
    }

    fn flash_rect(&self) -> Option<Rect> {
        let text = self.flash.as_ref()?;
        let (pw, ph) = self.label_rect(text, self.pxf(12.0));
        let (mx, my) = self.mouse;
        Some(Rect::xywh(mx + self.px(18.0), my + self.px(18.0), pw, ph))
    }

    fn scene_parts(&self) -> Vec<(Part, Rect)> {
        let mut v = Vec::new();
        let hs = self.handle_size() + 3;
        if let Some(sel) = self.sel {
            // Live there's no frame, handles or size label around the area.
            let area = if self.live { sel } else { sel.inflate(hs).union(&self.size_label(sel).0) };
            v.push((Part::Sel, area));
            if let Some(lay) = self.layout() {
                v.push((Part::Bars, lay.vbar));
                v.push((Part::Bars, lay.hbar));
                if let Some(p) = lay.palette {
                    v.push((Part::Bars, p));
                }
                if let Some((r, _)) = self.tooltip(&lay) {
                    v.push((Part::Bars, r));
                }
            }
        }
        if let Some(hw) = self.hover_rect() {
            v.push((Part::Hover, hw.inflate(hs).union(&self.size_label(hw).0)));
        }
        if let Some((r, _)) = self.hint() {
            v.push((Part::Hint, r));
        }
        if let Some(r) = self.magnifier_rect() {
            v.push((Part::Mag, r.inflate(3)));
        }
        if let Some(r) = self.flash_rect() {
            v.push((Part::Flash, r));
        }
        if let Some((r, _)) = self.remove_button() {
            v.push((Part::Remove, r.inflate(2)));
        }
        v
    }

    /// Invalidates what may have changed since the last call. Parts with
    /// static content (hover highlight, hint) are skipped if they didn't move,
    /// which keeps hovering over a maximized window cheap.
    fn invalidate(&mut self) {
        let new = self.scene_parts();
        // Live, the area itself is repainted only where its drawings changed
        // (see `live_damage`): the shell pushes repainted pixels to a window
        // that may cover a whole monitor.
        let live_damage = if self.live { self.live_damage() } else { None };
        for part in new.iter().chain(self.last_parts.iter()) {
            let is_static = matches!(part.0, Part::Hover | Part::Hint) || (self.live && part.0 == Part::Sel);
            if is_static && new.contains(part) && self.last_parts.contains(part) {
                continue;
            }
            let r = part.1.intersect(&self.bounds());
            if !r.is_empty() {
                self.host.invalidate(r);
            }
        }
        if let Some(r) = live_damage {
            self.host.invalidate(r);
        }
        self.last_parts = new;
    }

    /// Live: what to repaint of the area. All of it when the finished
    /// drawings changed or it starts or stops catching the mouse; otherwise
    /// around the shape being drawn and the text being typed, where they are
    /// now and where they were.
    fn live_damage(&mut self) -> Option<Rect> {
        let sel = self.sel?;
        let bounds = self.drawing_bounds();
        let catching = self.catching();
        let r = if !self.committed_ok || catching != self.painted_catching {
            Some(sel)
        } else if !self.comp_ok {
            match (self.painted_bounds, bounds) {
                (Some(a), Some(b)) => Some(a.union(&b)),
                (a, b) => a.or(b),
            }
        } else {
            None
        };
        self.painted_catching = catching;
        self.painted_bounds = bounds;
        r.map(|r| r.intersect(&sel)).filter(|r| !r.is_empty())
    }

    /// Where the shape being drawn and the text being typed are, with room
    /// for stroke width, outline, arrowhead, caret and edit box.
    fn drawing_bounds(&self) -> Option<Rect> {
        let shape = self.current.as_ref().and_then(|s| {
            let (lo, hi) = s.extent()?;
            let pad = match s {
                Shape::Pen { width, .. }
                | Shape::Marker { width, .. }
                | Shape::Line { width, .. }
                | Shape::Arrow { width, .. }
                | Shape::Rect { width, .. }
                | Shape::Ellipse { width, .. } => width * 2.0 + 16.0,
                _ => 8.0,
            };
            let (l, t) = ((lo.0 - pad).floor() as i32, (lo.1 - pad).floor() as i32);
            Some(Rect::new(l, t, (hi.0 + pad).ceil() as i32 + 1, (hi.1 + pad).ceil() as i32 + 1))
        });
        let edit = self.edit_rect().map(|r| r.inflate(self.px(2.0) + 1));
        match (shape, edit) {
            (Some(a), Some(b)) => Some(a.union(&b)),
            (a, b) => a.or(b),
        }
    }

    // ----- composition ------------------------------------------------------

    fn ensure_committed(&mut self) {
        let Some(sel) = self.sel else { return };
        if self.committed_ok {
            return;
        }
        let (sw, sh) = (sel.w(), sel.h());
        let len = sw as usize * sh as usize * 4;
        if self.live {
            // Drawings on a transparent layer, over the live screen.
            self.committed.clear();
            self.committed.resize(len, 0);
        } else {
            self.committed.resize(len, 0);
            let n = sw as usize * 4;
            for y in 0..sh {
                let src = (((sel.t + y) * self.w + sel.l) * 4) as usize;
                let dst = y as usize * n;
                self.committed[dst..dst + n].copy_from_slice(&self.shot[src..src + n]);
            }
        }
        annotate::render(&mut self.committed, sw, sh, &self.shapes, sel.l as f32, sel.t as f32, &self.fonts);
        self.committed_ok = true;
        self.comp_ok = false;
    }

    fn edit_rect(&self) -> Option<Rect> {
        let e = self.edit.as_ref()?;
        let sample = if e.text.is_empty() { "M" } else { &e.text };
        let (w, h) = text::measure(&self.fonts.bold, sample, e.size);
        let pad = self.px(4.0);
        Some(Rect::new(
            e.pos.0 as i32 - pad,
            e.pos.1 as i32 - pad,
            (e.pos.0 + w).ceil() as i32 + pad + 2,
            (e.pos.1 + h).ceil() as i32 + pad,
        ))
    }

    fn ensure_comp(&mut self) {
        let Some(sel) = self.sel else { return };
        self.ensure_committed();
        if self.comp_ok {
            return;
        }
        let (sw, sh) = (sel.w(), sel.h());
        let (ox, oy) = (sel.l as f32, sel.t as f32);
        let edit_rect = self.edit_rect().map(|r| r.offset(-sel.l, -sel.t));
        let edit_outline = self.edit_outline();
        self.comp.clear();
        self.comp.extend_from_slice(&self.committed);
        if let Some(cur) = &self.current {
            if let (true, Shape::Pixelate { a, b, patch: None, .. }) = (self.live, cur) {
                // The layer is see-through: preview the pixelation of the
                // screen under it.
                let at = self.backdrop_at.offset(-sel.l, -sel.t);
                if self.backdrop.len() == at.w() as usize * at.h() as usize * 4 {
                    let (l, t) = ((a.0.min(b.0) - ox).floor() as i32, (a.1.min(b.1) - oy).floor() as i32);
                    let (r, bt) = ((a.0.max(b.0) - ox).ceil() as i32, (a.1.max(b.1) - oy).ceil() as i32);
                    let area = Rect::new(l, t, r, bt).intersect(&Rect::new(0, 0, sw, sh)).intersect(&at);
                    if !area.is_empty() {
                        blit(&self.backdrop, at.w(), at.l, at.t, &mut self.comp, sw, area);
                    }
                }
            }
            annotate::render_one(&mut self.comp, sw, sh, cur, ox, oy, &self.fonts);
        }
        if let (Some(e), Some(er)) = (&self.edit, edit_rect) {
            let shape = Shape::Text { pos: e.pos, text: e.text.clone(), color: e.color, size: e.size, outline: edit_outline };
            annotate::render_one(&mut self.comp, sw, sh, &shape, ox, oy, &self.fonts);
            let mut cv = Canvas::new(&mut self.comp, sw, sh);
            cv.dashed_rect(er, Rgba(255, 255, 255, 190));
            if self.caret_on {
                let (_, lh) = text::line_metrics(&self.fonts.bold, e.size);
                let before = &e.text[..e.caret];
                let line = before.rsplit('\n').next().unwrap_or("");
                let row = before.matches('\n').count();
                let x = e.pos.0 - ox + text::line_width(&self.fonts.bold, line, e.size) + 1.0;
                let y = e.pos.1 - oy + lh * row as f32;
                let cw = (self.scale.round() as i32).max(2);
                cv.fill_px(Rect::xywh(x as i32, y as i32, cw, lh as i32), e.color);
            }
        }
        self.comp_ok = true;
    }

    /// Composes the scene into the back buffer for the given rectangles.
    pub fn render(&mut self, rects: &[Rect]) {
        let (w, h) = (self.w, self.h);
        let mut back = std::mem::take(&mut self.back);
        let catching = self.catching();
        for rc in rects {
            let rc = rc.intersect(&self.bounds());
            if rc.is_empty() {
                continue;
            }
            if self.live {
                fill_rect(&mut back, w, rc, 0);
            } else {
                blit(&self.dim, w, 0, 0, &mut back, w, rc);
            }
            if let Some(sel) = self.sel {
                self.ensure_comp();
                let i = rc.intersect(&sel);
                if !i.is_empty() {
                    blit(&self.comp, sel.w(), sel.l, sel.t, &mut back, w, i);
                    if catching {
                        // Invisible, but not see-through for the mouse.
                        catch_mouse(&mut back, w, i);
                    }
                }
            } else if let Some(hw) = self.hover_rect() {
                let i = rc.intersect(&hw);
                if !i.is_empty() {
                    blit(&self.shot, w, 0, 0, &mut back, w, i);
                }
            }
        }
        let mut cv = Canvas::new(&mut back, w, h);
        self.draw_ui(&mut cv);
        self.back = back;
    }

    // ----- UI drawing -------------------------------------------------------

    fn draw_ui(&self, cv: &mut Canvas) {
        if let Some(sel) = self.sel {
            // Live, the recording's red frame marks the area.
            if !self.live {
                self.draw_frame(cv, sel, !self.select_only());
                let (lr, lt) = self.size_label(sel);
                self.draw_label(cv, lr, &lt, self.pxf(12.0));
            }
            if let Some((r, _)) = self.remove_button() {
                self.draw_remove(cv, r);
            }
            if let Some(lay) = self.layout() {
                self.draw_bars(cv, &lay);
            }
        } else if let Some(hw) = self.hover_rect() {
            self.draw_frame(cv, hw, false);
            let (lr, lt) = self.size_label(hw);
            self.draw_label(cv, lr, &lt, self.pxf(12.0));
        }
        if let Some((r, t)) = self.hint() {
            cv.fill_rrect(r, self.pxf(8.0), LABEL_BG);
            let fpx = self.pxf(13.0);
            let tw = text::line_width(&self.fonts.ui, t, fpx);
            let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
            let (cx, cy) = r.center();
            cv.text(cx as f32 - tw / 2.0, cy as f32 - lh / 2.0, t, fpx, LABEL_FG, &self.fonts.ui);
        }
        if let Some(r) = self.magnifier_rect() {
            self.draw_magnifier(cv, r);
        }
        if let (Some(r), Some(t)) = (self.flash_rect(), &self.flash) {
            self.draw_label(cv, r, t, self.pxf(12.0));
        }
    }

    /// A drawing's ×: a dark disc with a light ring, red when pointed at.
    fn draw_remove(&self, cv: &mut Canvas, r: Rect) {
        let (cx, cy) = ((r.l + r.r) as f32 / 2.0, (r.t + r.b) as f32 / 2.0);
        let rad = r.w() as f32 / 2.0;
        let hot = matches!(self.drag, Drag::Remove(_)) || self.on_remove(self.mouse.0, self.mouse.1);
        cv.fill_circle(cx, cy, rad, Rgba(255, 255, 255, 215));
        cv.fill_circle(cx, cy, rad - self.pxf(1.5), if hot { Rgba(229, 57, 53, 255) } else { Rgba(30, 31, 34, 240) });
        cv.icon(Icon::Close, cx, cy, rad * 1.25, WHITE, &self.fonts);
    }

    fn draw_label(&self, cv: &mut Canvas, r: Rect, t: &str, fpx: f32) {
        cv.fill_rrect(r, self.pxf(4.0), LABEL_BG);
        let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
        let y = r.t as f32 + (r.h() as f32 - lh) / 2.0;
        cv.text(r.l as f32 + self.pxf(7.0), y, t, fpx, LABEL_FG, &self.fonts.ui);
    }

    fn draw_frame(&self, cv: &mut Canvas, r: Rect, handles: bool) {
        let t = (self.scale.round() as i32).max(1);
        frame_px(cv, r.inflate(t), t, ACCENT);
        if !handles {
            return;
        }
        let hs = self.handle_size();
        let (cx, cy) = r.center();
        for (x, y) in [(r.l, r.t), (cx, r.t), (r.r, r.t), (r.r, cy), (r.r, r.b), (cx, r.b), (r.l, r.b), (r.l, cy)] {
            let hr = Rect::xywh(x - hs / 2, y - hs / 2, hs, hs);
            cv.fill_px(hr, WHITE);
            frame_px(cv, hr, 1, ACCENT);
        }
    }

    fn draw_bars(&self, cv: &mut Canvas, lay: &Layout) {
        let rad = self.pxf(7.0);
        cv.fill_rrect(lay.vbar, rad, BAR_BG);
        if !lay.hbar.is_empty() {
            cv.fill_rrect(lay.hbar, rad, BAR_BG);
        }
        for s in &lay.seps {
            cv.fill_px(*s, Rgba(255, 255, 255, 40));
        }
        if let Some(p) = lay.palette {
            cv.fill_rrect(p, rad, BAR_BG);
        }
        let icon = self.pxf(20.0);
        let pressed = match self.drag {
            Drag::Button(b) => Some(b),
            _ => None,
        };
        for &(btn, r, _) in &lay.buttons {
            let hovered = self.hover_btn == Some(btn) && pressed.is_none_or(|p| p == btn);
            let inner = r.inflate(-self.px(3.0));
            let (cx, cy) = ((r.l + r.r) as f32 / 2.0, (r.t + r.b) as f32 / 2.0);
            let rr = self.pxf(5.0);
            match btn {
                Btn::Swatch(i) => {
                    let c = PALETTE[i];
                    let radius = inner.w() as f32 / 2.0;
                    if c == self.prefs.color {
                        cv.stroke_circle(cx, cy, radius - self.pxf(1.0), self.pxf(2.0), WHITE);
                    } else if hovered {
                        cv.stroke_circle(cx, cy, radius - self.pxf(1.0), self.pxf(1.5), Rgba(255, 255, 255, 110));
                    }
                    cv.fill_circle(cx, cy, radius - self.pxf(4.0), c);
                    if c == Rgba(0, 0, 0, 255) {
                        cv.stroke_circle(cx, cy, radius - self.pxf(4.0), 1.0, Rgba(255, 255, 255, 70));
                    }
                }
                Btn::Color => {
                    if hovered || self.palette_open {
                        cv.fill_rrect(inner, rr, HOVER_BG);
                    }
                    // The ring shows the outline that new drawings will get.
                    self.draw_outline_disc(cv, self.prefs.outline, cx, cy, self.pxf(9.5), false);
                    cv.fill_circle(cx, cy, self.pxf(6.5), self.prefs.color);
                }
                Btn::Size(i) => {
                    let kind = self.size_kind();
                    let value = self.size_value(kind);
                    let dim = Rgba(160, 163, 170, 255);
                    if i == 0 {
                        // Above the row: what it sizes, and the exact value
                        // (the wheel sets ones in between).
                        let fpx = self.pxf(11.5);
                        let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
                        let ly = r.t as f32 - lh - self.pxf(3.0);
                        cv.text(r.l as f32 + self.pxf(4.0), ly, kind.label(), fpx, dim, &self.fonts.ui);
                        let v = format!("{value}");
                        let right = (r.l + SIZE_PRESETS as i32 * r.w()) as f32 - self.pxf(4.0);
                        cv.text(right - text::line_width(&self.fonts.ui, &v, fpx), ly, &v, fpx, dim, &self.fonts.ui);
                    }
                    let ring = r.w().min(r.h()) as f32 / 2.0 - self.pxf(1.0);
                    if kind.presets()[i] == value {
                        cv.stroke_circle(cx, cy, ring, self.pxf(2.0), WHITE);
                    } else if hovered {
                        cv.stroke_circle(cx, cy, ring, self.pxf(1.5), Rgba(255, 255, 255, 110));
                    }
                    // Dots growing thin to thick, in the color drawings get.
                    let dot = self.pxf([1.5, 2.5, 3.5, 5.0, 7.0][i]);
                    let c = self.prefs.color;
                    cv.fill_circle(cx, cy, dot, c);
                    if annotate::luma(c) < 60 {
                        cv.stroke_circle(cx, cy, dot, 1.0, Rgba(255, 255, 255, 90));
                    }
                }
                Btn::Outline(m) => {
                    if m == OutlineMode::Off {
                        // Section label above the row of outline modes.
                        let fpx = self.pxf(11.5);
                        let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
                        let (lx, ly) = (r.l as f32 + self.pxf(4.0), r.t as f32 - lh - self.pxf(3.0));
                        cv.text(lx, ly, "Outline", fpx, Rgba(160, 163, 170, 255), &self.fonts.ui);
                    }
                    let radius = (r.w().min(r.h()) as f32 / 2.0 - self.pxf(4.5)).max(4.0);
                    if self.prefs.outline == m {
                        cv.stroke_circle(cx, cy, radius + self.pxf(2.5), self.pxf(2.0), WHITE);
                    } else if hovered {
                        cv.stroke_circle(cx, cy, radius + self.pxf(2.5), self.pxf(1.5), Rgba(255, 255, 255, 110));
                    }
                    self.draw_outline_disc(cv, m, cx, cy, radius, true);
                }
                _ => {
                    let active = matches!(btn, Btn::Tool(t) if self.tool == Some(t));
                    let enabled = match btn {
                        Btn::Undo => self.can_undo(),
                        Btn::Redo => !self.future.is_empty(),
                        Btn::Clear => !self.shapes.is_empty() || self.edit.is_some(),
                        _ => true,
                    };
                    if active {
                        cv.fill_rrect(inner, rr, ACCENT);
                    } else if hovered && enabled {
                        cv.fill_rrect(inner, rr, HOVER_BG);
                    }
                    let fg = if !enabled {
                        ICON_DIM
                    } else if active {
                        WHITE
                    } else {
                        ICON_FG
                    };
                    if let Some(ic) = btn.icon() {
                        let size = if btn == Btn::Custom { icon * 0.8 } else { icon };
                        cv.icon(ic, cx, cy, size, fg, &self.fonts);
                    }
                }
            }
        }
        if let Some((r, t)) = self.tooltip(lay) {
            self.draw_label(cv, r, t, self.pxf(12.0));
        }
    }

    /// A disc standing for an outline mode. In the palette (`picker`), the
    /// custom mode also shows a "+" since it opens the color picker.
    fn draw_outline_disc(&self, cv: &mut Canvas, m: OutlineMode, cx: f32, cy: f32, r: f32, picker: bool) {
        let faint = Rgba(255, 255, 255, 90);
        match m {
            OutlineMode::Off => {
                cv.stroke_circle(cx, cy, r - 0.75, 1.5, faint);
                if picker {
                    let k = r * 0.62;
                    cv.line(cx - k, cy + k, cx + k, cy - k, 1.5, faint);
                }
            }
            OutlineMode::Auto => {
                cv.fill_circle(cx, cy, r, WHITE);
                cv.fill_half_circle(cx, cy, r, annotate::OUTLINE_BLACK.alpha(255));
                cv.stroke_circle(cx, cy, r, 1.0, faint);
            }
            OutlineMode::White => cv.fill_circle(cx, cy, r, WHITE),
            OutlineMode::Black => {
                cv.fill_circle(cx, cy, r, annotate::OUTLINE_BLACK.alpha(255));
                cv.stroke_circle(cx, cy, r, 1.0, faint);
            }
            OutlineMode::Custom => {
                let c = self.prefs.outline_custom;
                cv.fill_circle(cx, cy, r, c);
                cv.stroke_circle(cx, cy, r, 1.0, faint);
                if picker {
                    let fg = if annotate::luma(c) > 150 { Rgba(20, 20, 22, 255) } else { WHITE };
                    cv.icon(Icon::Plus, cx, cy, r * 1.4, fg, &self.fonts);
                }
            }
        }
    }

    fn draw_magnifier(&self, cv: &mut Canvas, r: Rect) {
        let cell = self.px(8.0).max(5);
        let size = MAG_CELLS * cell;
        let half = MAG_CELLS / 2;
        let (mx, my) = self.mouse;
        let lens = Rect::xywh(r.l, r.t, size, size);
        cv.fill_px(lens.inflate(2), Rgba(0, 0, 0, 255));
        cv.fill_px(lens.inflate(1), WHITE);
        let pixel = |x: i32, y: i32| -> Rgba {
            if x < 0 || y < 0 || x >= self.w || y >= self.h {
                return Rgba(0, 0, 0, 255);
            }
            let k = ((y * self.w + x) * 4) as usize;
            Rgba(self.shot[k + 2], self.shot[k + 1], self.shot[k], 255)
        };
        for j in 0..MAG_CELLS {
            for i in 0..MAG_CELLS {
                let c = pixel(mx - half + i, my - half + j);
                cv.fill_px(Rect::xywh(lens.l + i * cell, lens.t + j * cell, cell, cell), c);
            }
        }
        let (cxp, cyp) = (lens.l + half * cell, lens.t + half * cell);
        cv.fill_px(Rect::new(lens.l, cyp, cxp, cyp + cell), Rgba(10, 132, 255, 60));
        cv.fill_px(Rect::new(cxp + cell, cyp, lens.r, cyp + cell), Rgba(10, 132, 255, 60));
        cv.fill_px(Rect::new(cxp, lens.t, cxp + cell, cyp), Rgba(10, 132, 255, 60));
        cv.fill_px(Rect::new(cxp, cyp + cell, cxp + cell, lens.b), Rgba(10, 132, 255, 60));
        let cc = Rect::xywh(cxp, cyp, cell, cell);
        frame_px(cv, cc.inflate(1), 1, Rgba(0, 0, 0, 255));
        frame_px(cv, cc, 1, WHITE);

        let lab = Rect::new(r.l - 2, lens.b + self.px(5.0), r.r + 2, r.b);
        cv.fill_rrect(lab, self.pxf(4.0), LABEL_BG);
        let c = pixel(mx, my);
        let fpx = self.pxf(11.0);
        let (_, lh) = text::line_metrics(&self.fonts.ui, fpx);
        let tx = lab.l as f32 + self.pxf(7.0);
        let line1 = match self.drag {
            Drag::NewSel { .. } | Drag::Resize { .. } => match self.sel {
                Some(s) => format!("{} × {}", s.w(), s.h()),
                None => String::new(),
            },
            _ => format!("X {}   Y {}", mx + self.ox, my + self.oy),
        };
        let top = lab.t as f32 + (lab.h() as f32 - 2.0 * lh) / 2.0;
        cv.text(tx, top, &line1, fpx, LABEL_FG, &self.fonts.ui);
        let sw = self.px(9.0);
        let sy = (top + lh * 1.5) as i32 - sw / 2;
        cv.fill_px(Rect::xywh(tx as i32, sy, sw, sw), WHITE);
        cv.fill_px(Rect::xywh(tx as i32 + 1, sy + 1, sw - 2, sw - 2), c);
        let hex = format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2);
        cv.text(tx + sw as f32 + self.pxf(5.0), top + lh, &hex, fpx, LABEL_FG, &self.fonts.ui);
    }

    // ----- editing ----------------------------------------------------------

    fn can_undo(&self) -> bool {
        !self.history.is_empty() || self.edit.is_some()
    }

    /// Turns the outline for new drawings (and the text being typed) on/off.
    fn set_outline(&mut self, m: OutlineMode) {
        self.prefs.outline = m;
        if m != OutlineMode::Off {
            self.prefs.outline_on = m;
        }
        self.comp_ok = false; // text being typed follows the setting
        let name = match m {
            OutlineMode::Off => "off",
            OutlineMode::Auto => "automatic",
            OutlineMode::White => "white",
            OutlineMode::Black => "black",
            OutlineMode::Custom => "custom",
        };
        self.show_flash(format!("Outline: {name}"));
        self.invalidate();
    }

    /// The outline for a drawing of `color` covering `area`, per the mode.
    fn resolve_outline(&self, color: Rgba, area: Rect) -> Option<Rgba> {
        match self.prefs.outline {
            OutlineMode::Off => None,
            OutlineMode::Auto => Some(annotate::auto_outline(color, self.background_luma(area))),
            OutlineMode::White => Some(annotate::OUTLINE_WHITE),
            OutlineMode::Black => Some(annotate::OUTLINE_BLACK),
            OutlineMode::Custom => Some(self.prefs.outline_custom.alpha(240)),
        }
    }

    /// The screen pixels drawings go on, and the editor rectangle they cover:
    /// the screenshot, or live the latest backdrop. Empty when there's none
    /// yet.
    fn source(&self) -> (&[u8], Rect) {
        let (px, at) = if self.live { (&self.backdrop, self.backdrop_at) } else { (&self.shot, self.bounds()) };
        if px.len() == at.w() as usize * at.h() as usize * 4 {
            (px, at)
        } else {
            (&[], Rect::default())
        }
    }

    /// Average brightness of the screen in an area (sampled).
    fn background_luma(&self, area: Rect) -> u8 {
        let (src, at) = self.source();
        let r = area.intersect(&at);
        if r.is_empty() {
            return 128;
        }
        let step = ((r.area() / 4000) as f64).sqrt().ceil().max(1.0) as i32;
        let (mut sum, mut n) = (0u64, 0u64);
        for y in (r.t..r.b).step_by(step as usize) {
            for x in (r.l..r.r).step_by(step as usize) {
                let i = (((y - at.t) * at.w() + x - at.l) * 4) as usize;
                sum += annotate::luma(Rgba(src[i + 2], src[i + 1], src[i], 255)) as u64;
                n += 1;
            }
        }
        (sum / n.max(1)) as u8
    }

    /// Re-picks the outline of the shape being drawn for where it now is.
    fn refresh_outline(&mut self) {
        let Some(s) = &self.current else { return };
        let (Some(color), Some((lo, hi))) = (s.color(), s.extent()) else { return };
        let pad = self.px(8.0);
        let area = Rect::new(lo.0 as i32 - pad, lo.1 as i32 - pad, hi.0 as i32 + pad + 1, hi.1 as i32 + pad + 1);
        let outline = self.resolve_outline(color, area);
        if let Some(s) = &mut self.current {
            s.set_outline(outline);
        }
    }

    /// The outline for the text being typed.
    fn edit_outline(&self) -> Option<Rgba> {
        match (&self.edit, self.edit_rect()) {
            (Some(e), Some(r)) => self.resolve_outline(e.color, r),
            _ => None,
        }
    }

    pub fn set_color(&mut self, c: Rgba) {
        self.prefs.color = c;
        if let Some(e) = &mut self.edit {
            e.color = c;
            self.comp_ok = false;
        }
        self.invalidate();
    }

    /// Saves the current shapes for undo; call before changing them.
    fn snapshot(&mut self) {
        self.history.push(self.shapes.clone());
        self.future.clear();
        self.forget_remove();
    }

    fn push_shape(&mut self, s: Shape) {
        if !s.is_degenerate() {
            self.snapshot();
            self.shapes.push(s);
            self.committed_ok = false;
        }
        self.comp_ok = false;
    }

    /// Makes a pixelate shape's final, safe pixels (text scrambled via OCR)
    /// from the clean screenshot (live, from the screen under the area).
    /// Frozen with the shape, so recordings can't reveal changes happening
    /// underneath either.
    fn finish_pixelate(&mut self, s: &mut Shape) {
        if s.is_degenerate() {
            return;
        }
        if let Shape::Pixelate { a, b, block, seed, patch } = s {
            self.host.set_cursor(Cursor::Wait);
            let (src, at) = self.source();
            let (ox, oy) = (at.l as f32, at.t as f32);
            let made = annotate::make_patch(src, at.w(), at.h(), (a.0 - ox, a.1 - oy), (b.0 - ox, b.1 - oy), *block, *seed, &self.fonts)
                .map(|mut p| {
                    p.x += at.l;
                    p.y += at.t;
                    p
                });
            // Live, a moved pixelate keeps its old pixels if there's nothing
            // to make new ones from: never plain pixelation in a recording.
            if made.is_some() || !self.live {
                *patch = made;
            }
        }
    }

    fn commit_edit(&mut self) {
        let outline = self.edit_outline();
        let Some(e) = self.edit.take() else { return };
        self.host.kill_timer(TIMER_CARET);
        let shape = Shape::Text { pos: e.pos, text: e.text, color: e.color, size: e.size, outline };
        match e.original {
            None => self.push_shape(shape),
            // Re-edited text: the snapshot was taken when editing began.
            Some((index, original)) => {
                let index = index.min(self.shapes.len());
                if same_text(&shape, &original) {
                    self.history.pop(); // nothing changed, so nothing to undo
                    self.shapes.insert(index, original);
                } else if !shape.is_degenerate() {
                    self.shapes.insert(index, shape);
                } // emptied: the text is deleted (undo brings it back)
                self.committed_ok = false;
                self.comp_ok = false;
            }
        }
    }

    fn undo(&mut self) {
        self.forget_remove();
        if let Some(e) = self.edit.take() {
            self.host.kill_timer(TIMER_CARET);
            // Abandoning a re-edit puts the original text back.
            if e.original.is_some() {
                if let Some(prev) = self.history.pop() {
                    self.shapes = prev;
                    self.committed_ok = false;
                }
            }
            self.comp_ok = false;
        } else if let Some(prev) = self.history.pop() {
            self.future.push(std::mem::replace(&mut self.shapes, prev));
            self.committed_ok = false;
        }
    }

    fn redo(&mut self) {
        self.forget_remove();
        if let Some(next) = self.future.pop() {
            self.history.push(std::mem::replace(&mut self.shapes, next));
            self.committed_ok = false;
        }
    }

    /// Where a drawing is, with its stroke (roughly: not arrowheads or
    /// outlines).
    fn shape_rect(&self, s: &Shape) -> Option<Rect> {
        let (lo, hi) = match s {
            Shape::Text { pos, text, size, .. } => {
                let (w, h) = text::measure(&self.fonts.bold, text, *size);
                (*pos, (pos.0 + w, pos.1 + h))
            }
            _ => s.extent()?,
        };
        let pad = match s {
            Shape::Pen { width, .. }
            | Shape::Marker { width, .. }
            | Shape::Line { width, .. }
            | Shape::Arrow { width, .. }
            | Shape::Rect { width, .. }
            | Shape::Ellipse { width, .. } => width / 2.0,
            _ => 0.0,
        };
        Some(Rect::new(
            (lo.0 - pad).floor() as i32,
            (lo.1 - pad).floor() as i32,
            (hi.0 + pad).ceil() as i32,
            (hi.1 + pad).ceil() as i32,
        ))
    }

    /// The × that removes the drawing under the cursor: on its top-right
    /// corner, kept inside the area; not while dragging something.
    fn remove_button(&self) -> Option<(Rect, usize)> {
        if !matches!(self.drag, Drag::None | Drag::Remove(_)) {
            return None;
        }
        let (sel, i) = (self.sel?, self.remove_for?);
        let b = self.shape_rect(self.shapes.get(i)?)?;
        let r = self.px(9.0).max(6);
        let cx = b.r.clamp(sel.l + r, (sel.r - r - 1).max(sel.l + r));
        let cy = b.t.clamp(sel.t + r, (sel.b - r - 1).max(sel.t + r));
        Some((Rect::new(cx - r, cy - r, cx + r + 1, cy + r + 1), i))
    }

    /// Whether a point is on the × (a little more forgiving than it looks).
    fn on_remove(&self, x: i32, y: i32) -> bool {
        self.remove_button().is_some_and(|(r, _)| r.inflate(self.px(2.0)).contains(x, y))
    }

    /// Shows the × of the drawing under `at`. After the pointer leaves the
    /// drawing and its ×, the × stays a moment, time to reach it.
    fn hover_remove(&mut self, at: Option<(i32, i32)>) {
        let on_x = at.is_some_and(|(x, y)| self.on_remove(x, y));
        let under = at.and_then(|(x, y)| self.shape_under(x, y, false));
        if on_x || under.is_some() {
            if !on_x {
                self.remove_for = under;
            }
            if self.remove_linger {
                self.remove_linger = false;
                self.host.kill_timer(TIMER_REMOVE);
            }
        } else if self.remove_for.is_some() && !self.remove_linger {
            self.remove_linger = true;
            self.host.set_timer(TIMER_REMOVE, REMOVE_LINGER_MS);
        }
    }

    /// Hides the × at once (the drawings are changing: indices move).
    fn forget_remove(&mut self) {
        self.remove_for = None;
        if self.remove_linger {
            self.remove_linger = false;
            self.host.kill_timer(TIMER_REMOVE);
        }
    }

    /// Removes drawing `i` (undo brings it back).
    fn remove_shape(&mut self, i: usize) {
        if i < self.shapes.len() {
            self.snapshot();
            self.shapes.remove(i);
            self.committed_ok = false;
        }
    }

    /// The topmost drawing under a point (only texts if `texts_only`).
    fn shape_under(&self, x: i32, y: i32, texts_only: bool) -> Option<usize> {
        let p = (x as f32 + 0.5, y as f32 + 0.5);
        let tol = self.pxf(5.0);
        self.shapes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, s)| (!texts_only || matches!(s, Shape::Text { .. })) && s.hit(p, tol, &self.fonts))
            .map(|(i, _)| i)
    }

    /// The drawing a press here would grab: any drawing with no tool
    /// selected, only texts with the text tool; drawing tools draw instead.
    fn shape_at(&self, x: i32, y: i32) -> Option<usize> {
        match self.tool {
            None => self.shape_under(x, y, false),
            Some(Tool::Text) => self.shape_under(x, y, true),
            Some(_) => None,
        }
    }

    /// Whether the point is over something a drag would move.
    fn over_shape(&self, x: i32, y: i32) -> bool {
        self.edit_rect().is_some_and(|r| r.contains(x, y)) || self.shape_at(x, y).is_some()
    }

    /// Shows a short message next to the cursor.
    pub fn show_flash(&mut self, msg: String) {
        self.flash = Some(msg);
        self.host.set_timer(TIMER_FLASH, 1100);
        self.invalidate();
    }

    /// The screenshot's color under the cursor, as `#RRGGBB`.
    pub fn color_under_cursor(&self) -> String {
        let (src, at) = self.source();
        if at.is_empty() {
            return "#000000".into();
        }
        let (x, y) = (self.mouse.0.clamp(at.l, at.r - 1) - at.l, self.mouse.1.clamp(at.t, at.b - 1) - at.t);
        let k = ((y * at.w() + x) * 4) as usize;
        format!("#{:02X}{:02X}{:02X}", src[k + 2], src[k + 1], src[k])
    }

    /// The next step number: one more than the highest so far.
    fn next_step(&self) -> u32 {
        self.shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Step { n, .. } => Some(*n),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Places the next step number; keeping the button down drags it.
    fn place_step(&mut self, x: i32, y: i32) {
        let size = self.prefs.step * self.scale;
        let r = (size / 2.0).ceil() as i32;
        let outline = self.resolve_outline(self.prefs.color, Rect::new(x - r, y - r, x + r, y + r));
        let n = self.next_step();
        self.push_shape(Shape::Step { pos: (x as f32, y as f32), n, color: self.prefs.color, size, outline });
        let index = self.shapes.len() - 1;
        self.drag = Drag::MoveShape { index, sx: x, sy: y, dx: 0, dy: 0, moved: true };
    }

    /// A click in the text being typed (the box didn't move): puts the
    /// caret there.
    fn click_caret(&mut self, x: i32, y: i32, orig: Pt) {
        let font = &self.fonts.bold;
        let Some(e) = self.edit.as_mut().filter(|e| e.pos == orig) else { return };
        e.place(x as f32 - e.pos.0, y as f32 - e.pos.1, font);
        self.caret_on = true;
        self.comp_ok = false;
    }

    /// Reopens a placed text for editing.
    fn edit_text(&mut self, index: usize) {
        let Some(Shape::Text { pos, text, color, size, .. }) = self.shapes.get(index).cloned() else { return };
        self.snapshot();
        let original = self.shapes.remove(index);
        let caret = text.len();
        self.edit = Some(TextEdit { pos, text, caret, color, size, original: Some((index, original)) });
        self.caret_on = true;
        self.committed_ok = false;
        self.comp_ok = false;
        self.host.set_timer(TIMER_CARET, 530);
    }

    fn start_text(&mut self, x: i32, y: i32) {
        let size = self.prefs.text * self.scale;
        let (_, lh) = text::line_metrics(&self.fonts.bold, size);
        self.edit = Some(TextEdit {
            pos: (x as f32, y as f32 - lh / 2.0),
            text: String::new(),
            caret: 0,
            color: self.prefs.color,
            size,
            original: None,
        });
        self.caret_on = true;
        self.comp_ok = false;
        self.host.set_timer(TIMER_CARET, 530);
    }

    fn start_shape(&mut self, tool: Tool, x: i32, y: i32) {
        let p = (x as f32 + 0.5, y as f32 + 0.5);
        let color = self.prefs.color;
        let width = self.prefs.stroke * self.scale;
        let outline = None; // picked by refresh_outline below
        self.current = Some(match tool {
            Tool::Pen => Shape::Pen { pts: vec![p], color, width, outline },
            Tool::Marker => Shape::Marker { pts: vec![p], color, width: self.prefs.marker * self.scale },
            Tool::Line => Shape::Line { a: p, b: p, color, width, outline },
            Tool::Arrow => Shape::Arrow { a: p, b: p, color, width, outline },
            Tool::Rect => Shape::Rect { a: p, b: p, color, width, outline },
            Tool::Ellipse => Shape::Ellipse { a: p, b: p, color, width, outline },
            Tool::Pixelate => Shape::Pixelate {
                a: (x as f32, y as f32),
                b: (x as f32, y as f32),
                block: self.prefs.pixel * self.scale,
                seed: annotate::new_seed(),
                patch: None,
            },
            Tool::Text | Tool::Step => return,
        });
        self.refresh_outline();
        self.comp_ok = false;
    }

    fn update_shape(&mut self, x: i32, y: i32, constrain: bool) {
        let p = (x as f32 + 0.5, y as f32 + 0.5);
        match &mut self.current {
            Some(Shape::Pen { pts, .. }) | Some(Shape::Marker { pts, .. }) => {
                if pts.last().is_none_or(|l| annotate::dist(*l, p) >= 1.0) {
                    pts.push(p);
                }
            }
            Some(Shape::Line { a, b, .. }) | Some(Shape::Arrow { a, b, .. }) => {
                *b = if constrain { annotate::snap_angle(*a, p) } else { p };
            }
            Some(Shape::Rect { a, b, .. }) | Some(Shape::Ellipse { a, b, .. }) => {
                *b = if constrain { annotate::snap_square(*a, p) } else { p };
            }
            Some(Shape::Pixelate { a, b, .. }) => {
                let q = (x as f32, y as f32);
                *b = if constrain { annotate::snap_square(*a, q) } else { q };
            }
            _ => {}
        }
        self.refresh_outline();
        self.comp_ok = false;
    }

    pub fn final_image(&mut self) -> Option<(i32, i32, Vec<u8>)> {
        self.commit_edit();
        self.current = None;
        let sel = self.sel?;
        self.ensure_committed();
        Some((sel.w(), sel.h(), self.committed.clone()))
    }

    /// The selection as layers: its pixels without drawings, and the drawings
    /// relative to its top-left corner (so a pin can be edited again).
    pub fn layers(&mut self) -> Option<(i32, i32, Vec<u8>, Vec<Shape>)> {
        if self.live {
            return None; // there's no screenshot
        }
        self.commit_edit();
        self.current = None;
        let sel = self.sel?;
        let mut base = Vec::with_capacity(sel.w() as usize * sel.h() as usize * 4);
        for y in sel.t..sel.b {
            let i = ((y * self.w + sel.l) * 4) as usize;
            base.extend_from_slice(&self.shot[i..i + sel.w() as usize * 4]);
        }
        let mut shapes = self.shapes.clone();
        for s in &mut shapes {
            s.translate(-(sel.l as f32), -(sel.t as f32));
        }
        Some((sel.w(), sel.h(), base, shapes))
    }

    /// Starts with `sel` selected and `shapes` (relative to its top-left
    /// corner) drawn on it, e.g. to edit a pinned capture again.
    pub fn preset(&mut self, sel: Rect, shapes: Vec<Shape>) {
        let sel = sel.intersect(&self.bounds());
        if sel.is_empty() {
            return;
        }
        self.shapes = shapes;
        for s in &mut self.shapes {
            s.translate(sel.l as f32, sel.t as f32);
        }
        self.set_sel(Some(sel));
        self.committed_ok = false;
        self.comp_ok = false;
        self.invalidate();
    }

    /// The selected area in screen coordinates (where a pin of it goes).
    pub fn selection_on_screen(&self) -> Option<Rect> {
        self.sel.map(|s| s.offset(self.ox, self.oy))
    }

    /// The area to record (in screen coordinates), its drawings and the
    /// format chosen.
    pub fn record_request(&mut self) -> Option<RecordRequest> {
        self.commit_edit();
        let sel = self.sel?;
        let mut shapes = self.shapes.clone();
        for s in &mut shapes {
            s.translate(-(sel.l as f32), -(sel.t as f32));
        }
        Some(RecordRequest { region: sel.offset(self.ox, self.oy), shapes, format: self.prefs.format })
    }

    /// Switches recordings between GIF and MP4 (Tab).
    fn toggle_format(&mut self) {
        self.prefs.format = self.prefs.format.other();
        // The hint keeps its place, so it isn't repainted by itself.
        if let Some((r, _)) = self.hint() {
            self.host.invalidate(r);
        }
    }

    // ----- input ------------------------------------------------------------

    /// Sets the cursor for what's under the mouse.
    pub fn update_cursor(&mut self) {
        let (x, y) = self.mouse;
        let handle_cursor = |h: Handle| match h {
            Handle::N | Handle::S => Cursor::SizeNS,
            Handle::E | Handle::W => Cursor::SizeWE,
            Handle::NW | Handle::SE => Cursor::SizeNWSE,
            Handle::NE | Handle::SW => Cursor::SizeNESW,
        };
        let id = match self.drag {
            Drag::Move { .. } | Drag::MoveShape { .. } | Drag::MoveEdit { .. } | Drag::MoveBar { .. } => Cursor::Move,
            Drag::Resize { h, .. } => handle_cursor(h),
            Drag::Draw | Drag::NewSel { .. } | Drag::Pending => Cursor::Cross,
            Drag::Button(_) | Drag::Remove(_) => Cursor::Hand,
            Drag::None => {
                if self.hit_button(x, y).is_some() || self.on_remove(x, y) {
                    Cursor::Hand
                } else if self.on_bar_background(x, y) {
                    Cursor::Move
                } else if self.on_ui(x, y) {
                    Cursor::Arrow
                } else if let Some(sel) = self.sel {
                    if let Some(h) = self.hit_handle(x, y) {
                        handle_cursor(h)
                    } else if self.over_shape(x, y) {
                        Cursor::Move
                    } else if let Some(t) = self.tool {
                        if t == Tool::Text {
                            Cursor::IBeam
                        } else {
                            Cursor::Cross
                        }
                    } else if self.live {
                        Cursor::Arrow
                    } else if sel.contains(x, y) && !self.select_only() {
                        Cursor::Move
                    } else {
                        Cursor::Cross
                    }
                } else {
                    Cursor::Cross
                }
            }
        };
        self.host.set_cursor(id);
    }

    pub fn on_move(&mut self, x: i32, y: i32, shift: bool) {
        let (x, y) = (x.clamp(0, self.w - 1), y.clamp(0, self.h - 1));
        self.mouse = (x, y);
        match self.drag {
            Drag::None => {
                self.hover_btn = self.hit_button(x, y);
                self.hover_remove(Some((x, y)));
                if self.sel.is_none() {
                    self.hover_win = self.window_at(x, y);
                }
            }
            Drag::Pending => {
                let th = self.px(4.0).max(3);
                if (x - self.down.0).abs() > th || (y - self.down.1).abs() > th {
                    let (ax, ay) = self.down;
                    self.drag = Drag::NewSel { ax, ay };
                    self.set_sel(Some(Rect::from_points(ax, ay, x, y)));
                }
            }
            Drag::NewSel { ax, ay } => self.set_sel(Some(Rect::from_points(ax, ay, x, y))),
            Drag::Move { orig, sx, sy } => {
                let dx = (x - sx).clamp(-orig.l, self.w - orig.r);
                let dy = (y - sy).clamp(-orig.t, self.h - orig.b);
                self.set_sel(Some(orig.offset(dx, dy)));
            }
            Drag::Resize { h, orig, sx, sy } => {
                let (dx, dy) = (x - sx, y - sy);
                let (mut l, mut t, mut r, mut b) = (orig.l, orig.t, orig.r, orig.b);
                match h {
                    Handle::N => t += dy,
                    Handle::S => b += dy,
                    Handle::W => l += dx,
                    Handle::E => r += dx,
                    Handle::NW => (l, t) = (l + dx, t + dy),
                    Handle::NE => (r, t) = (r + dx, t + dy),
                    Handle::SW => (l, b) = (l + dx, b + dy),
                    Handle::SE => (r, b) = (r + dx, b + dy),
                }
                let mut s = Rect::from_points(l, t, r, b).intersect(&self.bounds());
                s.l = s.l.min(self.w - 1);
                s.t = s.t.min(self.h - 1);
                s.r = s.r.max(s.l + 1);
                s.b = s.b.max(s.t + 1);
                self.set_sel(Some(s));
            }
            Drag::MoveShape { index, sx, sy, dx, dy, moved } => {
                let (nx, ny) = (x - sx, y - sy);
                let th = self.px(3.0).max(2);
                if moved || nx.abs() > th || ny.abs() > th {
                    if !moved {
                        self.snapshot();
                        // Pixelate pixels are remade where it lands. Live they
                        // move along meanwhile: the recording mustn't get
                        // plain pixelation, or the area uncovered.
                        if let (false, Some(Shape::Pixelate { patch, .. })) = (self.live, self.shapes.get_mut(index)) {
                            *patch = None;
                        }
                    }
                    if let Some(s) = self.shapes.get_mut(index) {
                        s.translate((nx - dx) as f32, (ny - dy) as f32);
                        self.committed_ok = false;
                    }
                    self.drag = Drag::MoveShape { index, sx, sy, dx: nx, dy: ny, moved: true };
                }
            }
            Drag::MoveEdit { sx, sy, orig } => {
                if let Some(e) = &mut self.edit {
                    e.pos = (orig.0 + (x - sx) as f32, orig.1 + (y - sy) as f32);
                    self.comp_ok = false;
                }
            }
            Drag::Draw => self.update_shape(x, y, shift),
            Drag::Button(_) => self.hover_btn = self.hit_button(x, y),
            Drag::Remove(_) => {}
            Drag::MoveBar { sx, sy, orig } => {
                if let Some(lay) = self.layout() {
                    let (vw, vh) = (lay.vbar.w(), lay.vbar.h());
                    let x = (orig.0 + x - sx).clamp(0, (self.w - vw).max(0));
                    let y = (orig.1 + y - sy).clamp(0, (self.h - vh).max(0));
                    self.bar_at = Some((x, y));
                }
            }
        }
        self.update_cursor();
        self.invalidate();
    }

    pub fn on_down(&mut self, x: i32, y: i32, dbl: bool) -> Option<Action> {
        self.mouse = (x, y);
        self.down = (x, y);
        self.host.capture_mouse(true);

        if dbl
            && !self.live
            && self.tool.is_none()
            && self.edit.is_none()
            && self.hit_button(x, y).is_none()
            && !self.on_remove(x, y)
            && self.shape_at(x, y).is_none()
            && self.sel.is_some_and(|s| s.contains(x, y))
        {
            return Some(self.finish());
        }
        if let Some(b) = self.hit_button(x, y) {
            self.drag = Drag::Button(b);
            self.invalidate();
            return None;
        }
        if self.palette_open {
            self.palette_open = false;
            self.invalidate();
            return None;
        }
        if let Some((_, i)) = self.remove_button().filter(|_| self.on_remove(x, y)) {
            self.drag = Drag::Remove(i);
            self.update_cursor();
            self.invalidate();
            return None;
        }
        if self.on_ui(x, y) {
            if self.on_bar_background(x, y) {
                if let Some(lay) = self.layout() {
                    self.drag = Drag::MoveBar { sx: x, sy: y, orig: (lay.vbar.l, lay.vbar.t) };
                    self.update_cursor();
                    self.invalidate();
                }
            }
            return None;
        }
        if let Some(e) = &self.edit {
            if self.edit_rect().is_some_and(|r| r.contains(x, y)) {
                self.drag = Drag::MoveEdit { sx: x, sy: y, orig: e.pos };
                self.update_cursor();
                return None;
            }
            self.commit_edit();
        }
        if let Some(sel) = self.sel {
            if let Some(h) = self.hit_handle(x, y) {
                self.drag = Drag::Resize { h, orig: sel, sx: x, sy: y };
            } else if let Some(index) = self.shape_at(x, y) {
                self.drag = Drag::MoveShape { index, sx: x, sy: y, dx: 0, dy: 0, moved: false };
            } else if let Some(tool) = self.tool {
                if tool == Tool::Text {
                    self.start_text(x, y);
                } else if tool == Tool::Step {
                    self.place_step(x, y);
                } else {
                    self.start_shape(tool, x, y);
                    self.drag = Drag::Draw;
                }
            } else if self.live {
                // The area is fixed, and without a tool it belongs to the
                // windows underneath (clicks reach it only on drawings).
            } else if sel.contains(x, y) && !self.select_only() {
                self.drag = Drag::Move { orig: sel, sx: x, sy: y };
            } else {
                self.drag = Drag::Pending;
            }
        } else if !self.live {
            self.drag = Drag::Pending;
        }
        self.update_cursor();
        self.invalidate();
        None
    }

    pub fn on_up(&mut self, x: i32, y: i32) -> Option<Action> {
        let (x, y) = (x.clamp(0, self.w - 1), y.clamp(0, self.h - 1));
        self.host.capture_mouse(false);
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        let mut action = None;
        match drag {
            Drag::Pending => {
                // A click: snap to the window (or monitor) under the cursor.
                if let Some(r) = self.window_at(x, y) {
                    self.set_sel(Some(r));
                    self.hover_win = None;
                    action = self.on_selected();
                }
            }
            Drag::NewSel { .. } => {
                if let Some(s) = self.sel {
                    if s.w() < 3 || s.h() < 3 {
                        self.set_sel(None);
                        self.hover_win = self.window_at(x, y);
                    } else {
                        action = self.on_selected();
                    }
                }
            }
            Drag::Draw => {
                if let Some(mut s) = self.current.take() {
                    self.finish_pixelate(&mut s);
                    self.push_shape(s);
                }
            }
            Drag::Button(b) => {
                if self.hit_button(x, y) == Some(b) {
                    action = self.activate(b);
                }
            }
            Drag::Remove(i) => {
                if self.on_remove(x, y) {
                    self.remove_shape(i);
                }
            }
            // A click on a placed text (no drag) edits it.
            Drag::MoveShape { index, moved: false, .. } => {
                if matches!(self.shapes.get(index), Some(Shape::Text { .. })) {
                    self.edit_text(index);
                }
            }
            Drag::MoveShape { index, moved: true, .. } => {
                if let Some(mut s) = self.shapes.get(index).filter(|s| matches!(s, Shape::Pixelate { .. })).cloned() {
                    self.finish_pixelate(&mut s);
                    self.shapes[index] = s;
                    self.committed_ok = false;
                }
            }
            Drag::MoveEdit { orig, .. } => self.click_caret(x, y, orig),
            Drag::Move { .. } | Drag::Resize { .. } | Drag::MoveBar { .. } | Drag::None => {}
        }
        self.hover_btn = self.hit_button(x, y);
        self.hover_remove(Some((x, y)));
        self.update_cursor();
        self.invalidate();
        action
    }

    fn activate(&mut self, b: Btn) -> Option<Action> {
        match b {
            Btn::Tool(t) => {
                self.commit_edit();
                self.tool = if self.tool == Some(t) { None } else { Some(t) };
                self.palette_open = false;
                None
            }
            Btn::Color => {
                self.palette_open = !self.palette_open;
                None
            }
            Btn::Swatch(i) => {
                self.palette_open = false;
                self.set_color(PALETTE[i]);
                None
            }
            Btn::Custom => {
                self.palette_open = false;
                Some(Action::ChooseColor)
            }
            Btn::Size(i) => {
                let kind = self.size_kind();
                self.set_size(kind.presets()[i.min(SIZE_PRESETS - 1)]);
                None
            }
            Btn::Outline(OutlineMode::Custom) => Some(Action::ChooseOutlineColor),
            Btn::Outline(m) => {
                self.set_outline(m);
                None
            }
            Btn::Undo => {
                self.undo();
                None
            }
            Btn::Redo => {
                self.redo();
                None
            }
            Btn::Clear => {
                self.clear_drawings();
                None
            }
            Btn::Record(_) => Some(Action::Record),
            Btn::Pin => Some(Action::Pin),
            Btn::Copy => Some(Action::Copy),
            Btn::Save => Some(Action::Save),
            Btn::Close => Some(Action::Close),
        }
    }

    /// Recording and Ctrl+PrtSc modes: selecting the area is all there is to
    /// do.
    fn select_only(&self) -> bool {
        self.record_mode || self.instant_pin
    }

    /// What selecting an area does by itself (record or pin), if anything.
    fn on_selected(&self) -> Option<Action> {
        if self.record_mode {
            Some(Action::Record)
        } else if self.instant_pin {
            Some(Action::Pin)
        } else {
            None
        }
    }

    /// Enter, double-click or Ctrl+C: copy, and when editing a pin also
    /// update it.
    fn finish(&self) -> Action {
        if self.finish_pins || self.instant_pin {
            Action::Pin
        } else {
            Action::Copy
        }
    }

    /// Right click steps back: cancel drawing → close palette → finish text →
    /// drop tool → drop selection → close.
    pub fn on_right(&mut self) -> Option<Action> {
        if matches!(self.drag, Drag::Draw) {
            self.current = None;
            self.drag = Drag::None;
            self.comp_ok = false;
            self.host.capture_mouse(false);
        } else if !matches!(self.drag, Drag::None) {
            return None;
        } else if self.palette_open {
            self.palette_open = false;
        } else if self.edit.is_some() {
            self.commit_edit();
        } else if self.tool.is_some() {
            self.tool = None;
        } else if self.live {
            return None; // the area stays; the recording bar stops it
        } else if self.sel.is_some() {
            self.set_sel(None);
            self.hover_win = self.window_at(self.mouse.0, self.mouse.1);
        } else {
            return Some(Action::Close);
        }
        self.update_cursor();
        self.invalidate();
        None
    }

    pub fn on_wheel(&mut self, delta: i32) {
        let dir = delta.signum() as f32;
        if dir == 0.0 {
            return;
        }
        let kind = self.size_kind();
        let (_, _, step) = kind.range();
        self.set_size(self.size_value(kind) + step * dir);
    }

    /// Which size the wheel and the palette change now.
    fn size_kind(&self) -> SizeKind {
        if self.edit.is_some() || self.tool == Some(Tool::Text) {
            return SizeKind::Text;
        }
        match self.tool {
            Some(Tool::Marker) => SizeKind::Marker,
            Some(Tool::Step) => SizeKind::Step,
            Some(Tool::Pixelate) => SizeKind::Pixel,
            _ => SizeKind::Stroke,
        }
    }

    fn size_value(&self, kind: SizeKind) -> f32 {
        match kind {
            SizeKind::Stroke => self.prefs.stroke,
            SizeKind::Marker => self.prefs.marker,
            SizeKind::Text => self.prefs.text,
            SizeKind::Step => self.prefs.step,
            SizeKind::Pixel => self.prefs.pixel,
        }
    }

    /// Sets the current tool's size (within its range) for what's drawn
    /// next, and for the text being typed.
    fn set_size(&mut self, v: f32) {
        let kind = self.size_kind();
        let (min, max, _) = kind.range();
        let v = v.clamp(min, max);
        *match kind {
            SizeKind::Stroke => &mut self.prefs.stroke,
            SizeKind::Marker => &mut self.prefs.marker,
            SizeKind::Text => &mut self.prefs.text,
            SizeKind::Step => &mut self.prefs.step,
            SizeKind::Pixel => &mut self.prefs.pixel,
        } = v;
        if let Some(e) = &mut self.edit {
            e.size = v * self.scale;
            self.comp_ok = false;
        }
        self.show_flash(format!("{} {v}", kind.label()));
        self.invalidate();
    }

    pub fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_CARET => {
                self.caret_on = !self.caret_on;
                self.comp_ok = false;
            }
            TIMER_FLASH => {
                self.host.kill_timer(TIMER_FLASH);
                self.flash = None;
            }
            TIMER_REMOVE => self.forget_remove(),
            _ => {}
        }
        self.invalidate();
    }

    /// A key press: `vk` is a [`key`] code or an uppercase ASCII letter.
    pub fn on_key(&mut self, vk: u16, mods: Mods) -> Option<Action> {
        let Mods { ctrl, shift } = mods;

        if self.edit.is_some() {
            match vk {
                key::ESCAPE => self.commit_edit(),
                key::ENTER if ctrl => self.commit_edit(),
                _ if self.caret_key(vk, ctrl) => {}
                _ if ctrl && vk == b'V' as u16 => {
                    if let Some(t) = self.host.clipboard_text() {
                        if let Some(e) = &mut self.edit {
                            e.insert(&t.replace("\r\n", "\n").replace('\r', "\n"));
                            self.caret_on = true;
                            self.comp_ok = false;
                        }
                    }
                }
                _ if ctrl && vk == b'Z' as u16 => self.undo(),
                _ if ctrl && (vk == b'C' as u16 || vk == b'S' as u16 || vk == b'P' as u16) => {
                    self.commit_edit();
                    return self.on_key(vk, mods);
                }
                _ => return None, // typed characters arrive through on_char
            }
            self.invalidate();
            return None;
        }
        if self.live {
            return self.on_live_key(vk, mods);
        }

        let mut action = None;
        match vk {
            key::ESCAPE => {
                if matches!(self.drag, Drag::Draw) {
                    return self.on_right();
                } else if self.palette_open {
                    self.palette_open = false;
                } else {
                    return Some(Action::Close);
                }
            }
            key::ENTER if self.sel.is_some() => action = Some(self.finish()),
            // Where recording is on offer: choosing the area to record, or
            // the toolbar's record button.
            key::TAB if self.record_mode || (self.sel.is_some() && !self.select_only()) => self.toggle_format(),
            key::LEFT | key::RIGHT | key::UP | key::DOWN => {
                if let (Some(s), Drag::None) = (self.sel, self.drag) {
                    let step = if shift { 10 } else { 1 };
                    let (dx, dy) = match vk {
                        key::LEFT => (-step, 0),
                        key::RIGHT => (step, 0),
                        key::UP => (0, -step),
                        _ => (0, step),
                    };
                    let r = if ctrl {
                        // Ctrl+arrows resize from the bottom-right corner.
                        Rect::new(s.l, s.t, (s.r + dx).max(s.l + 1), (s.b + dy).max(s.t + 1)).intersect(&self.bounds())
                    } else {
                        let dx = dx.clamp(-s.l, self.w - s.r);
                        let dy = dy.clamp(-s.t, self.h - s.b);
                        s.offset(dx, dy)
                    };
                    self.set_sel(Some(r));
                }
            }
            key::DELETE | key::BACKSPACE if matches!(self.drag, Drag::None) => self.delete_under_cursor(),
            _ if !ctrl && vk == b'C' as u16 => action = Some(Action::CopyColor),
            _ if ctrl => {
                let key = vk as u8;
                match key {
                    b'C' if shift && self.sel.is_some() && !self.select_only() => action = Some(Action::CopyDataUrl),
                    b'C' if self.sel.is_some() => action = Some(self.finish()),
                    b'S' if self.sel.is_some() => action = Some(Action::Save),
                    b'P' if self.sel.is_some() && !self.select_only() => action = Some(Action::Pin),
                    b'Z' if shift => self.redo(),
                    b'Z' => self.undo(),
                    b'Y' => self.redo(),
                    b'A' => {
                        let m = self.monitor_at(self.mouse.0, self.mouse.1);
                        self.set_sel(Some(m));
                        action = self.on_selected();
                    }
                    _ => {}
                }
            }
            _ if self.sel.is_some() && !self.select_only() => {
                let key = vk as u8;
                if key == b'G' {
                    action = Some(Action::Record);
                } else if key == b'O' {
                    self.toggle_outline();
                } else if let Some(t) = TOOLS.iter().find(|t| t.3 == key) {
                    action = self.activate(Btn::Tool(t.0));
                }
            }
            _ => {}
        }
        self.update_cursor();
        self.invalidate();
        action
    }

    /// Moves the caret of the text being typed for the arrows and Home/End
    /// (with Ctrl: by words, to the start or end of the text), and deletes
    /// for Delete. Backspace arrives as a character.
    fn caret_key(&mut self, vk: u16, ctrl: bool) -> bool {
        let font = &self.fonts.bold;
        let Some(e) = &mut self.edit else { return false };
        match vk {
            key::LEFT => e.left(ctrl),
            key::RIGHT => e.right(ctrl),
            key::UP => e.vertical(false, font),
            key::DOWN => e.vertical(true, font),
            key::HOME => e.home(ctrl),
            key::END => e.end(ctrl),
            key::DELETE => e.delete(),
            _ => return false,
        }
        self.caret_on = true;
        self.comp_ok = false;
        true
    }

    /// Keys while drawing on a recording: only the drawing ones. Esc steps
    /// back like a right-click; nothing finishes or closes.
    fn on_live_key(&mut self, vk: u16, Mods { ctrl, shift }: Mods) -> Option<Action> {
        match vk {
            key::ESCAPE => return self.on_right(),
            key::DELETE | key::BACKSPACE if matches!(self.drag, Drag::None) => self.delete_under_cursor(),
            _ if ctrl => match vk as u8 {
                b'Z' if shift => self.redo(),
                b'Z' => self.undo(),
                b'Y' => self.redo(),
                _ => {}
            },
            _ if vk == b'O' as u16 => self.toggle_outline(),
            _ => {
                if let Some(t) = TOOLS.iter().find(|t| t.3 as u16 == vk) {
                    self.activate(Btn::Tool(t.0));
                }
            }
        }
        self.update_cursor();
        self.invalidate();
        None
    }

    /// Delete: removes the drawing under the cursor.
    fn delete_under_cursor(&mut self) {
        if let Some(i) = self.shape_under(self.mouse.0, self.mouse.1, false) {
            self.remove_shape(i);
        }
    }

    /// O: turns the outline off, or back on as it was.
    fn toggle_outline(&mut self) {
        let m = if self.prefs.outline == OutlineMode::Off { self.prefs.outline_on } else { OutlineMode::Off };
        self.set_outline(m);
    }

    /// Removes every drawing (undo brings them back).
    fn clear_drawings(&mut self) {
        self.commit_edit();
        if !self.shapes.is_empty() {
            self.snapshot();
            self.shapes.clear();
            self.committed_ok = false;
        }
        self.comp_ok = false;
    }

}

/// Drawing on a recording ([`Mode::Live`]): what the window shell uses.
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows shell draws on recordings so far
impl Editor {
    /// Live: whether the user is drawing (a tool is picked or a text is being
    /// typed). Then the whole area takes the mouse and the window should
    /// have the keyboard; otherwise clicks reach the windows underneath,
    /// except on the toolbar and on drawings.
    pub fn drawing(&self) -> bool {
        self.live && (self.tool.is_some() || self.edit.is_some())
    }

    fn catching(&self) -> bool {
        self.drawing()
    }

    /// Live: pixels of the screen under rectangle `at` (editor coordinates)
    /// as BGRA; pixelate and the automatic outline work from them. The shell
    /// grabs them as a press starts something: around the press, or all of
    /// the area when [`Editor::pixelating`].
    pub fn set_backdrop(&mut self, px: Vec<u8>, at: Rect) {
        self.backdrop = px;
        self.backdrop_at = at;
    }

    /// Live: whether a press or release now starts, moves or finishes a
    /// pixelate, which needs the screen under all of the area.
    pub fn pixelating(&self) -> bool {
        let moving = match self.drag {
            Drag::MoveShape { index, .. } => matches!(self.shapes.get(index), Some(Shape::Pixelate { .. })),
            _ => false,
        };
        self.tool == Some(Tool::Pixelate) || matches!(self.current, Some(Shape::Pixelate { .. })) || moving
    }

    /// Live: the recording bar's place, which the toolbar keeps clear of.
    pub fn set_avoid(&mut self, r: Option<Rect>) {
        self.avoid = r;
    }

    /// Whether the drawings may have changed since the last render, i.e.
    /// [`Editor::live_layer`] may give something new.
    pub fn layer_changed(&self) -> bool {
        !self.comp_ok || !self.committed_ok
    }

    /// Live: the drawings as the recording should show them now, relative
    /// to the area: the finished ones, the one being drawn and the text being
    /// typed. A pixelate goes in only once finished, never as its preview:
    /// plain pixelation of text can be read back.
    pub fn live_layer(&self) -> Vec<Shape> {
        let Some(sel) = self.sel else { return Vec::new() };
        let mut v: Vec<Shape> =
            self.shapes.iter().filter(|s| !matches!(s, Shape::Pixelate { patch: None, .. })).cloned().collect();
        if let Some(cur) = self.current.as_ref().filter(|s| !matches!(s, Shape::Pixelate { .. }) && !s.is_degenerate()) {
            v.push(cur.clone());
        }
        if let Some(e) = self.edit.as_ref().filter(|e| !e.text.trim().is_empty()) {
            let outline = self.edit_outline();
            v.push(Shape::Text { pos: e.pos, text: e.text.clone(), color: e.color, size: e.size, outline });
        }
        for s in &mut v {
            s.translate(-(sel.l as f32), -(sel.t as f32));
        }
        v
    }

    /// Where the × of the drawing under the cursor is (debug self-tests).
    #[cfg(debug_assertions)]
    pub fn remove_button_at(&self) -> Option<(i32, i32)> {
        self.remove_button().map(|(r, _)| r.center())
    }

    /// The mouse left the window (live: it went over the screen underneath).
    pub fn on_leave(&mut self) {
        if matches!(self.drag, Drag::None) {
            self.hover_btn = None;
            self.hover_remove(None);
            self.invalidate();
        }
    }

    /// Live: another app took the keyboard. Stop drawing, so the area gives
    /// the mouse back to the windows underneath.
    pub fn release(&mut self) {
        if matches!(self.drag, Drag::Draw) {
            self.current = None;
            self.drag = Drag::None;
            self.comp_ok = false;
            self.host.capture_mouse(false);
        }
        self.commit_edit();
        self.tool = None;
        self.palette_open = false;
        self.invalidate();
    }
}

impl Editor {
    /// A typed character for the text being edited (Enter as `'\r'`,
    /// Backspace as `'\u{8}'`).
    pub fn on_char(&mut self, ch: char) {
        let Some(e) = &mut self.edit else { return };
        match ch {
            '\r' | '\n' => e.insert("\n"),
            '\u{8}' => e.backspace(),
            ch if !ch.is_control() => e.insert(ch.encode_utf8(&mut [0; 4])),
            _ => return,
        }
        self.caret_on = true;
        self.comp_ok = false;
        self.invalidate();
    }
}

/// Drives the real input handlers to type, move, re-edit and undo text
/// (debug self-test).
#[cfg(debug_assertions)]
pub fn text_editing_selftest(fonts: Arc<Fonts>) -> Result<String, String> {
    let (w, h) = (800, 500);
    let mut ov = Editor::new(Box::new(NullHost), test_screen(w, h, vec![255u8; (w * h * 4) as usize]), fonts, Mode::Capture, 1.0);
    ov.sel = Some(Rect::new(50, 50, 750, 450));
    let text = |ov: &Editor| match ov.shapes.first() {
        Some(Shape::Text { pos, text, .. }) => Ok((*pos, text.clone())),
        other => Err(format!("expected one text shape, found {other:?}")),
    };
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };

    // Type "Hello" with the text tool, then leave the tool (commits it).
    ov.tool = Some(Tool::Text);
    ov.on_down(200, 200, false);
    ov.on_up(200, 200);
    "Hello".chars().for_each(|c| ov.on_char(c));
    ov.activate(Btn::Tool(Tool::Text));
    let (p0, _) = text(&ov)?;

    // Drag it by (100, 50).
    let (gx, gy) = (p0.0 as i32 + 10, p0.1 as i32 + 10);
    ov.on_down(gx, gy, false);
    ov.on_move(gx + 50, gy + 25, false);
    ov.on_move(gx + 100, gy + 50, false);
    ov.on_up(gx + 100, gy + 50);
    let (p1, _) = text(&ov)?;
    check(p1 == (p0.0 + 100.0, p0.1 + 50.0), "dragging didn't move the text")?;
    ov.undo();
    check(text(&ov)?.0 == p0, "undo didn't restore the position")?;
    ov.redo();
    check(text(&ov)?.0 == p1, "redo didn't move it back")?;

    // Double-clicking a text must not copy-and-close.
    check(!matches!(ov.on_down(gx + 100, gy + 50, true), Some(Action::Copy)), "double-click on text copied")?;
    ov.on_up(gx + 100, gy + 50);
    ov.commit_edit();

    // A click (no drag) reopens it; typing and dragging the box apply.
    ov.on_down(gx + 100, gy + 50, false);
    ov.on_up(gx + 100, gy + 50);
    check(ov.edit.is_some() && ov.shapes.is_empty(), "clicking the text didn't open it for editing")?;
    ov.on_char('!');
    ov.on_down(gx + 100, gy + 50, false);
    ov.on_move(gx + 130, gy + 70, false);
    ov.on_up(gx + 130, gy + 70);
    ov.commit_edit();
    let (p2, t2) = text(&ov)?;
    check(t2 == "Hello!" && p2 == (p1.0 + 30.0, p1.1 + 20.0), "editing or moving the edit box failed")?;
    ov.undo();
    check(text(&ov)? == (p1, "Hello".into()), "undo didn't restore the text before editing")?;

    // Abandoning a re-edit (Ctrl+Z while typing) keeps the original.
    ov.on_down(gx + 100, gy + 50, false);
    ov.on_up(gx + 100, gy + 50);
    ov.on_char('X');
    ov.undo();
    check(ov.edit.is_none() && text(&ov)? == (p1, "Hello".into()), "abandoned re-edit lost the text")?;

    // The caret: typing, Backspace and Delete work where it is; the arrows,
    // Home/End and clicks move it (also over accented letters, and without
    // moving the selection).
    let none = Mods::default();
    let ctrl = Mods { ctrl: true, shift: false };
    let typed = |ov: &Editor| ov.edit.as_ref().map(|e| (e.text.clone(), e.caret)).unwrap_or_default();
    let sel = ov.sel;
    ov.tool = Some(Tool::Text);
    ov.on_down(200, 320, false);
    ov.on_up(200, 320);
    "Hello".chars().for_each(|c| ov.on_char(c));
    ov.on_key(key::LEFT, none);
    ov.on_key(key::LEFT, none);
    ov.on_char('X');
    check(typed(&ov) == ("HelXlo".into(), 4), "typing after Left didn't insert at the caret")?;
    check(ov.sel == sel, "the arrows moved the selection while typing")?;
    ov.on_char('\u{8}');
    ov.on_key(key::DELETE, none);
    check(typed(&ov) == ("Helo".into(), 3), "Backspace or Delete at the caret failed")?;
    ov.on_key(key::HOME, none);
    check(typed(&ov).1 == 0, "Home didn't go to the line start")?;
    ov.on_key(key::END, none);
    " world".chars().for_each(|c| ov.on_char(c));
    ov.on_key(key::LEFT, ctrl);
    check(typed(&ov).1 == 5, "Ctrl+Left didn't go to the word start")?;
    ov.on_key(key::LEFT, ctrl);
    ov.on_key(key::RIGHT, ctrl);
    check(typed(&ov).1 == 5, "Ctrl+Right didn't go to the next word")?;
    ov.on_key(key::END, ctrl);
    "\nárvíz".chars().for_each(|c| ov.on_char(c));
    let (fonts, size) = (ov.fonts.clone(), ov.edit.as_ref().map_or(0.0, |e| e.size));
    let font = &fonts.bold;
    ov.on_key(key::UP, none);
    let up = text::offset_at(font, "Helo world", size, text::line_width(font, "árvíz", size));
    check(typed(&ov).1 == up, "Up didn't keep the caret's x")?;
    ov.on_key(key::END, none);
    ov.on_key(key::DOWN, none);
    check(typed(&ov).1 == "Helo world\nárvíz".len(), "Down from a longer line didn't go to the end")?;
    ov.on_key(key::HOME, none);
    ov.on_key(key::UP, none);
    ov.on_key(key::DOWN, none);
    ov.on_key(key::RIGHT, none);
    ov.on_key(key::RIGHT, none);
    ov.on_char('Z');
    check(typed(&ov) == ("Helo world\nárZvíz".into(), 15), "moving over accented letters failed")?;
    ov.on_char('\u{8}');
    ov.on_key(key::LEFT, none);
    ov.on_key(key::DELETE, none);
    ov.on_key(key::LEFT, none);
    ov.on_char('\u{8}');
    check(typed(&ov) == ("Helo worldávíz".into(), 10), "deleting around accented letters failed")?;
    ov.on_key(key::UP, none);
    check(typed(&ov).1 == 0, "Up on the first line didn't go to the start")?;
    ov.on_key(key::DOWN, none);
    check(typed(&ov).1 == "Helo worldávíz".len(), "Down on the last line didn't go to the end")?;
    ov.comp_ok = false;
    ov.ensure_comp(); // draws the caret mid-text
    let pos = ov.edit.as_ref().map_or((0.0, 0.0), |e| e.pos);
    let (cx, cy) = (pos.0 as i32 + 1, (pos.1 + size / 2.0) as i32);
    ov.on_down(cx, cy, false);
    ov.on_up(cx, cy);
    check(typed(&ov).1 == 0, "clicking in the text didn't move the caret there")?;
    ov.on_key(key::ESCAPE, none);
    check(ov.shapes.last().is_some_and(|s| matches!(s, Shape::Text { text, .. } if text == "Helo worldávíz")), "the edited text wasn't placed")?;
    Ok("type, drag, undo/redo, click to edit, drag while editing, abandon edit, caret keys and clicks".into())
}

/// Drives the real input handlers for step numbers, moving drawings,
/// deleting and picking a color (debug self-test).
#[cfg(debug_assertions)]
pub fn drawing_selftest(fonts: Arc<Fonts>) -> Result<String, String> {
    let (w, h) = (800, 500);
    let mut shot = vec![255u8; (w * h * 4) as usize];
    let k = ((400 * w + 700) * 4) as usize;
    shot[k..k + 4].copy_from_slice(&[0xFF, 0x90, 0x1E, 255]); // #1E90FF at (700, 400)
    let mut ov = Editor::new(Box::new(NullHost), test_screen(w, h, shot), fonts, Mode::Capture, 1.0);
    ov.sel = Some(Rect::new(50, 50, 750, 450));
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    let steps = |ov: &Editor| -> Vec<(u32, Pt)> {
        ov.shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Step { n, pos, .. } => Some((*n, *pos)),
                _ => None,
            })
            .collect()
    };
    let draw = |ov: &mut Editor, tool: Tool, a: (i32, i32), b: (i32, i32)| {
        ov.tool = Some(tool);
        ov.on_down(a.0, a.1, false);
        ov.on_move(b.0, b.1, false);
        ov.on_up(b.0, b.1);
        ov.tool = None;
    };

    // Step numbers count up; holding the button down drags the new one.
    ov.tool = Some(Tool::Step);
    for x in [100, 200, 300] {
        ov.on_down(x, 100, false);
        if x == 300 {
            ov.on_move(320, 120, false);
        }
        ov.on_up(x, 100);
    }
    let s = steps(&ov);
    check(s.iter().map(|s| s.0).collect::<Vec<_>>() == [1, 2, 3], "steps weren't numbered 1, 2, 3")?;
    check(s[2].1 == (320.0, 120.0), "dragging a new step didn't move it")?;
    ov.undo();
    ov.on_down(400, 100, false);
    ov.on_up(400, 100);
    check(steps(&ov).last().map(|s| s.0) == Some(3), "after undo, the next step wasn't 3")?;

    // With no tool, an arrow is grabbed and moved anywhere along it.
    draw(&mut ov, Tool::Arrow, (100, 300), (200, 300));
    ov.on_down(150, 300, false);
    ov.on_move(150, 340, false);
    ov.on_up(150, 340);
    let moved = matches!(ov.shapes.last(), Some(Shape::Arrow { a, b, .. }) if a.1 == 340.5 && b.1 == 340.5);
    check(moved, "dragging an arrow didn't move it")?;

    // A rectangle is grabbed by its border; inside still moves the selection.
    draw(&mut ov, Tool::Rect, (400, 250), (600, 400));
    ov.on_down(500, 330, false);
    check(matches!(ov.drag, Drag::Move { .. }), "clicking inside a rectangle grabbed it")?;
    ov.on_up(500, 330);
    ov.on_down(400, 330, false);
    ov.on_move(410, 330, false);
    ov.on_up(410, 330);
    let moved = matches!(ov.shapes.last(), Some(Shape::Rect { a, .. }) if a.0 == 410.5);
    check(moved, "dragging a rectangle's border didn't move it")?;

    // Delete removes the drawing under the cursor; undo brings it back.
    let count = ov.shapes.len();
    ov.mouse = (150, 340);
    ov.on_key(key::DELETE, Mods::default());
    let arrows = |ov: &Editor| ov.shapes.iter().filter(|s| matches!(s, Shape::Arrow { .. })).count();
    check(ov.shapes.len() == count - 1 && arrows(&ov) == 0, "Delete didn't remove the arrow under the cursor")?;
    ov.undo();
    check(ov.shapes.len() == count && arrows(&ov) == 1, "undo didn't restore the deleted arrow")?;

    // Hovering a drawing shows its ×, which removes it. After the pointer
    // leaves, the × stays a moment, then hides.
    let count = ov.shapes.len();
    ov.on_move(410, 330, false); // the rectangle's border
    let (cx, cy) = ov.remove_button().ok_or("hovering a drawing shows no ×")?.0.center();
    ov.on_move(700, 120, false);
    check(ov.remove_button().is_some(), "the × vanished as soon as the pointer left")?;
    ov.on_timer(TIMER_REMOVE);
    check(ov.remove_button().is_none(), "the × didn't hide")?;
    ov.on_move(410, 330, false);
    ov.on_move(cx, cy, false);
    check(ov.remove_button().is_some(), "the × hid while the pointer went to it")?;
    check(!matches!(ov.on_down(cx, cy, true), Some(Action::Copy)), "double-clicking the × copied")?;
    ov.on_up(cx, cy);
    let rects = |ov: &Editor| ov.shapes.iter().filter(|s| matches!(s, Shape::Rect { .. })).count();
    check(ov.shapes.len() == count - 1 && rects(&ov) == 0, "clicking the × didn't remove the rectangle")?;
    ov.undo();
    check(ov.shapes.len() == count && rects(&ov) == 1, "undo didn't bring the rectangle back")?;

    // The palette's sizes follow the tool, like the wheel: stroke width
    // without one, text size with the text tool (and the text being typed).
    let click = |ov: &mut Editor, b: Btn| -> Result<(), String> {
        let r = ov.layout().and_then(|l| l.buttons.iter().find(|x| x.0 == b).map(|x| x.1)).ok_or(format!("no {b:?} button"))?;
        let (x, y) = r.center();
        ov.on_down(x, y, false);
        ov.on_up(x, y);
        Ok(())
    };
    ov.tool = None;
    click(&mut ov, Btn::Color)?;
    click(&mut ov, Btn::Size(4))?;
    check(ov.prefs.stroke == 12.0 && ov.palette_open, "the thickest size didn't set the stroke width to 12")?;
    ov.on_wheel(-120);
    check(ov.prefs.stroke == 11.0, "the wheel didn't step the stroke width down from 12")?;
    click(&mut ov, Btn::Tool(Tool::Text))?;
    click(&mut ov, Btn::Color)?;
    click(&mut ov, Btn::Size(0))?;
    check(ov.prefs.text == 14.0 && ov.prefs.stroke == 11.0, "with the text tool, a size didn't set the text size alone")?;
    ov.palette_open = false;
    ov.on_down(150, 420, false);
    ov.on_up(150, 420);
    "Hi".chars().for_each(|c| ov.on_char(c));
    click(&mut ov, Btn::Color)?;
    click(&mut ov, Btn::Size(2))?;
    check(ov.edit.as_ref().is_some_and(|e| e.size == 28.0), "a size didn't resize the text being typed")?;
    ov.commit_edit();
    ov.palette_open = false;
    ov.tool = None;
    (ov.prefs.stroke, ov.prefs.text) = (3.0, 20.0); // sizes carry over to later editors

    // C copies the screen color under the cursor.
    ov.mouse = (700, 400);
    check(matches!(ov.on_key(b'C' as u16, Mods::default()), Some(Action::CopyColor)), "C didn't ask to copy the color")?;
    check(ov.color_under_cursor() == "#1E90FF", "wrong color under the cursor")?;
    Ok("steps 1-2-3, drag while placing, move arrow/rect, delete + undo, × removes, palette sizes follow the tool, color #1E90FF".into())
}

/// What finishing a capture does in each mode, and the Pin button (debug
/// self-test).
#[cfg(debug_assertions)]
pub fn pin_mode_selftest(fonts: Arc<Fonts>) -> Result<String, String> {
    let (w, h) = (800, 500);
    let editor = |mode| {
        let mut ov = Editor::new(Box::new(NullHost), test_screen(w, h, vec![255u8; (w * h * 4) as usize]), fonts.clone(), mode, 1.0);
        ov.sel = Some(Rect::new(100, 100, 400, 300));
        ov
    };
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    let ctrl = Mods { ctrl: true, shift: false };
    let ctrl_shift = Mods { ctrl: true, shift: true };

    let mut ov = editor(Mode::Capture);
    check(matches!(ov.on_key(key::ENTER, Mods::default()), Some(Action::Copy)), "Enter didn't copy")?;
    check(matches!(ov.on_key(b'C' as u16, ctrl), Some(Action::Copy)), "Ctrl+C didn't copy")?;
    check(matches!(ov.on_key(b'C' as u16, ctrl_shift), Some(Action::CopyDataUrl)), "Ctrl+Shift+C didn't copy a data URL")?;
    check(matches!(ov.on_key(b'P' as u16, ctrl), Some(Action::Pin)), "Ctrl+P didn't pin")?;
    let pin = ov.layout().and_then(|l| l.buttons.iter().find(|b| b.0 == Btn::Pin).map(|b| b.1));
    let Some(pin) = pin else { return Err("no Pin button next to Copy".into()) };
    let (cx, cy) = pin.center();
    ov.on_down(cx, cy, false);
    check(matches!(ov.on_up(cx, cy), Some(Action::Pin)), "the Pin button didn't pin")?;
    ov.ox = -1920;
    ov.oy = 40;
    check(ov.selection_on_screen() == Some(Rect::new(-1820, 140, -1520, 340)), "selection not in screen coordinates")?;

    // Ctrl+PrtSc: dragging an area, or clicking a window, pins it at once;
    // there are no toolbars.
    let mut ov = editor(Mode::Pin);
    ov.sel = None;
    ov.on_down(100, 100, false);
    ov.on_move(200, 150, false);
    ov.on_move(300, 220, false);
    check(matches!(ov.on_up(300, 220), Some(Action::Pin)), "selecting an area didn't pin it at once")?;
    check(ov.selection_on_screen() == Some(Rect::new(100, 100, 300, 220)), "pinned the wrong area")?;
    check(ov.layout().is_none(), "Ctrl+PrtSc mode shows toolbars")?;
    let mut ov = editor(Mode::Pin);
    ov.sel = None;
    ov.on_down(400, 250, false);
    check(matches!(ov.on_up(400, 250), Some(Action::Pin)), "clicking didn't pin the window under the cursor")?;

    // Editing a pin: Enter, Ctrl+C and double-click update it.
    let mut ov = editor(Mode::EditPin);
    check(matches!(ov.on_key(key::ENTER, Mods::default()), Some(Action::Pin)), "Enter didn't update the pin")?;
    check(matches!(ov.on_key(b'C' as u16, ctrl), Some(Action::Pin)), "Ctrl+C didn't update the pin")?;
    check(matches!(ov.on_key(b'C' as u16, ctrl_shift), Some(Action::CopyDataUrl)), "Ctrl+Shift+C didn't copy a data URL of the pin")?;
    check(matches!(ov.on_down(250, 200, true), Some(Action::Pin)), "double-click didn't update the pin")?;
    check(ov.layout().is_some(), "editing a pin has no toolbars")?;

    let mut ov = editor(Mode::Record);
    check(ov.on_key(b'P' as u16, ctrl).is_none(), "Ctrl+P pinned in recording mode")?;
    check(!matches!(ov.on_key(b'C' as u16, ctrl_shift), Some(Action::CopyDataUrl)), "Ctrl+Shift+C copied a data URL in recording mode")?;

    // Tab switches the recording format, both when choosing the area to
    // record and in the editor, and the request carries it.
    let start = ov.prefs.format;
    ov.sel = None;
    ov.on_key(key::TAB, Mods::default());
    check(ov.prefs.format == start.other(), "Tab didn't switch the format while choosing the area")?;
    let mut ov = editor(Mode::Capture);
    let start = ov.prefs.format;
    ov.on_key(key::TAB, Mods::default());
    check(ov.record_request().map(|r| r.format) == Some(start.other()), "Tab didn't switch the recorded format")?;
    check(matches!(ov.on_key(b'G' as u16, Mods::default()), Some(Action::Record)), "G didn't record")?;
    let mut ov = editor(Mode::Pin);
    let start = ov.prefs.format;
    ov.on_key(key::TAB, Mods::default());
    check(ov.prefs.format == start, "Tab switched the format in Ctrl+PrtSc mode")?;

    // Editing a pin again: its picture goes back on the screenshot, the
    // selection and drawings are restored, and the layers come back the same.
    let mut screen = test_screen(w, h, vec![255u8; (w * h * 4) as usize]);
    let (pw, ph) = (200, 150);
    let picture: Vec<u8> = (0..pw * ph).flat_map(|i| [(i % 256) as u8, 40, 90, 255]).collect();
    let at = screen.place((750, 420), pw, ph, &picture);
    check(at == Rect::new(600, 350, 800, 500), "a picture sticking out wasn't moved inside")?;
    let mut ov = Editor::new(Box::new(NullHost), screen, fonts.clone(), Mode::EditPin, 1.0);
    let shapes = vec![Shape::Rect { a: (10.5, 10.5), b: (50.5, 40.5), color: PALETTE[0], width: 3.0, outline: None }];
    ov.preset(at, shapes.clone());
    let (lw, lh, base, back) = ov.layers().ok_or("no selection after preset")?;
    check((lw, lh) == (pw, ph) && base == picture, "the picture didn't come back unchanged")?;
    check(format!("{back:?}") == format!("{shapes:?}"), "the drawings didn't come back unchanged")?;
    check(matches!(ov.on_key(key::ENTER, Mods::default()), Some(Action::Pin)), "Enter didn't finish the edit")?;
    Ok("Enter copies, Ctrl+Shift+C copies a data URL, Ctrl+P pins; Ctrl+PrtSc pins on selection; editing restores picture and drawings".into())
}

/// Drives live mode (drawing on a recording) through the real input
/// handlers: the area is fixed and see-through, catches the mouse only while
/// drawing, repaints only around what changes, and the layer handed to the
/// recording follows the drawings (debug self-test).
#[cfg(debug_assertions)]
pub fn live_selftest(fonts: Arc<Fonts>) -> Result<String, String> {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Records what the editor asks to repaint.
    struct DamageHost(Rc<RefCell<Vec<Rect>>>);
    impl Host for DamageHost {
        fn invalidate(&mut self, r: Rect) {
            self.0.borrow_mut().push(r);
        }
        fn set_cursor(&mut self, _: Cursor) {}
        fn set_timer(&mut self, _: usize, _: u32) {}
        fn kill_timer(&mut self, _: usize) {}
        fn capture_mouse(&mut self, _: bool) {}
        fn clipboard_text(&mut self) -> Option<String> {
            None
        }
    }

    let (w, h) = (800, 500);
    let screen = Screen { w, h, pixels: Vec::new(), monitors: vec![Rect::new(0, 0, w, h)], windows: Vec::new(), mouse: (0, 0), origin: (0, 0) };
    let damage = Rc::new(RefCell::new(Vec::new()));
    let mut ov = Editor::new(Box::new(DamageHost(damage.clone())), screen, fonts, Mode::Live, 1.0);
    let area = Rect::new(100, 100, 500, 400);
    // A rectangle drawn before recording; it stays editable.
    ov.preset(area, vec![Shape::Rect { a: (10.5, 10.5), b: (60.5, 40.5), color: PALETTE[0], width: 3.0, outline: None }]);
    ov.set_backdrop(vec![255u8; (area.w() * area.h() * 4) as usize], area);
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    let alpha = |ov: &Editor, x: i32, y: i32| ov.back[((y * w + x) * 4 + 3) as usize];
    let none = Mods::default();
    let ctrl = Mods { ctrl: true, shift: false };
    let all = ov.bounds();

    // Only the drawing toolbar (with Clear): no copy, pin, save, record, close.
    let lay = ov.layout().ok_or("no toolbar")?;
    check(lay.buttons.iter().any(|b| b.0 == Btn::Clear), "no Clear button")?;
    let capture_actions = lay.buttons.iter().any(|b| matches!(b.0, Btn::Copy | Btn::Pin | Btn::Save | Btn::Close | Btn::Record(_)));
    check(!capture_actions, "the live toolbar has capture actions")?;

    // See-through except on drawings and the toolbar.
    ov.render(&[all]);
    check(alpha(&ov, 300, 250) == 0 && alpha(&ov, 20, 20) == 0, "not see-through without a tool")?;
    check(alpha(&ov, 110, 125) > 0, "the rectangle drawn before recording isn't shown")?;
    check(alpha(&ov, lay.vbar.l + 2, lay.vbar.t + 20) > 200, "the toolbar isn't shown")?;
    check(!ov.layer_changed(), "unchanged drawings reported as changed")?;

    // Hovering the toolbar doesn't repaint the area.
    damage.borrow_mut().clear();
    let (bx, by) = lay.buttons[0].1.center();
    ov.on_move(bx, by, false);
    check(!damage.borrow().iter().any(|r| r.intersect(&area) == area), "hovering the toolbar repaints the whole area")?;

    // Picking a tool makes the area (only) catch the mouse.
    ov.on_key(b'A' as u16, none);
    check(ov.drawing(), "picking a tool didn't start drawing")?;
    ov.render(&[all]);
    check(alpha(&ov, 300, 250) == 1, "the area doesn't catch the mouse while drawing")?;
    check(alpha(&ov, 20, 20) == 0, "outside the area catches the mouse")?;

    // The arrow goes into the recording while it's drawn, relative to the
    // area, and only around it is repainted.
    ov.on_down(200, 200, false);
    damage.borrow_mut().clear();
    ov.on_move(240, 220, false);
    let repainted: i64 = damage.borrow().iter().map(|r| r.intersect(&area).area()).sum();
    check(repainted < area.area() / 4, "drawing a small arrow repaints most of the area")?;
    ov.on_move(300, 250, false);
    check(ov.layer_changed(), "drawing didn't report a change")?;
    let layer = ov.live_layer();
    let drawn = matches!(layer.as_slice(), [Shape::Rect { .. }, Shape::Arrow { a, .. }] if *a == (100.5, 100.5));
    check(drawn, "the arrow being drawn isn't in the recording, relative to the area")?;
    ov.on_up(300, 250);
    check(ov.live_layer().len() == 2, "the finished arrow isn't in the recording")?;

    // Pixelate: previewed over the screen, kept out of the recording until
    // finished, then in it with its frozen pixels.
    ov.on_key(b'X' as u16, none);
    ov.on_down(320, 300, false);
    ov.on_move(420, 360, false);
    check(ov.live_layer().len() == 2, "an unfinished pixelate went into the recording")?;
    ov.render(&[all]);
    check(alpha(&ov, 370, 330) == 255, "no pixelate preview over the screen")?;
    ov.on_up(420, 360);
    let layer = ov.live_layer();
    let frozen = layer.iter().any(|s| matches!(s, Shape::Pixelate { patch: Some(p), .. } if (p.x, p.y) == (220, 200)));
    check(frozen, "the finished pixelate isn't in the recording where it was drawn")?;

    // Nothing finishes, closes, moves the area or changes the format; Esc and
    // right-click step back to no tool, then do nothing.
    let format = ov.prefs.format;
    for (k, m) in [(key::ENTER, none), (b'C' as u16, ctrl), (b'S' as u16, ctrl), (b'P' as u16, ctrl), (b'A' as u16, ctrl)]
        .into_iter()
        .chain([(key::TAB, none), (b'G' as u16, none), (b'C' as u16, none), (key::LEFT, none)])
    {
        check(ov.on_key(k, m).is_none(), &format!("key {k:#x} did something"))?;
    }
    check(ov.sel == Some(area) && ov.prefs.format == format, "a key moved the area or switched the format")?;
    check(ov.on_key(key::ESCAPE, none).is_none() && !ov.drawing(), "Esc didn't stop drawing")?;
    check(ov.on_key(key::ESCAPE, none).is_none() && ov.on_right().is_none(), "Esc or right-click closed")?;
    check(ov.sel == Some(area), "the area changed")?;

    // Without a tool, a drawing can still be dragged.
    ov.on_down(250, 225, false);
    ov.on_move(250, 265, false);
    ov.on_up(250, 265);
    let moved = ov.live_layer().iter().any(|s| matches!(s, Shape::Arrow { a, .. } if *a == (100.5, 140.5)));
    check(moved, "dragging the arrow didn't move it")?;

    // Its × removes it from the recording. On the way to the ×, the pointer
    // may cross the screen underneath (leaving the window): the × waits.
    ov.on_move(250, 265, false);
    let (cx, cy) = ov.remove_button().ok_or("pointing at a drawing shows no ×")?.0.center();
    ov.on_leave();
    check(ov.remove_button().is_some(), "the × vanished when the pointer left the drawing")?;
    ov.on_move(cx, cy, false);
    ov.on_down(cx, cy, false);
    ov.on_up(cx, cy);
    check(ov.live_layer().len() == 2, "the × didn't remove the arrow from the recording")?;
    ov.undo();
    check(ov.live_layer().len() == 3, "undo didn't bring the arrow back")?;

    // Delete removes the drawing under the cursor, Clear all of them; undo
    // brings them back.
    ov.on_move(110, 125, false);
    ov.on_key(key::DELETE, none);
    check(ov.live_layer().len() == 2, "Delete didn't remove the rectangle")?;
    ov.activate(Btn::Clear);
    check(ov.live_layer().is_empty(), "Clear didn't remove everything")?;
    ov.undo();
    check(ov.live_layer().len() == 2, "undo didn't bring the drawings back")?;

    // Text goes into the recording as it's typed (not the caret or box).
    ov.on_key(b'T' as u16, none);
    ov.on_down(150, 350, false);
    ov.on_up(150, 350);
    "Hi".chars().for_each(|c| ov.on_char(c));
    let typed = matches!(ov.live_layer().last(), Some(Shape::Text { text, .. }) if text == "Hi");
    check(typed && ov.drawing(), "the text being typed isn't in the recording")?;
    ov.on_key(key::ESCAPE, none);
    check(ov.live_layer().len() == 3, "the typed text wasn't kept")?;

    // The toolbar drags by its background (it may sit inside a full-screen
    // area), stays on screen, and its buttons work where it lands.
    let bar = ov.layout().ok_or("no toolbar")?.vbar;
    let (gx, gy) = (bar.l + 2, bar.t + 2);
    check(ov.hit_button(gx, gy).is_none() && ov.on_bar_background(gx, gy), "the toolbar has no background to drag")?;
    ov.on_down(gx, gy, false);
    ov.on_move(gx - 150, gy + 10, false);
    ov.on_move(gx - 300, gy + 20, false);
    ov.on_up(gx - 300, gy + 20);
    let moved = ov.layout().ok_or("no toolbar")?;
    check(moved.vbar == bar.offset(-300, 20), "dragging the toolbar's background didn't move it")?;
    check(ov.live_layer().len() == 3, "dragging the toolbar drew or changed something")?;
    let pen = moved.buttons.iter().find(|b| b.0 == Btn::Tool(Tool::Pen)).ok_or("no pen button")?.1;
    let (px, py) = pen.center();
    ov.on_down(px, py, false);
    ov.on_up(px, py);
    check(ov.tool == Some(Tool::Pen), "a button of the moved toolbar doesn't work")?;
    ov.on_down(moved.vbar.l + 2, moved.vbar.t + 2, false);
    ov.on_move(0, 0, false);
    ov.on_up(0, 0);
    check(ov.layout().is_some_and(|l| l.vbar.l == 0 && l.vbar.t == 0), "the toolbar can be dragged off screen")?;

    // Layered windows need premultiplied pixels: color never above alpha,
    // with the palette, a tooltip and a flash showing.
    ov.palette_open = true;
    ov.hover_btn = Some(Btn::Clear);
    ov.show_flash("Size 3".into());
    ov.remove_for = Some(0);
    ov.render(&[all]);
    let bad = ov.back.chunks_exact(4).position(|p| p[0].max(p[1]).max(p[2]) > p[3]);
    check(bad.is_none(), &format!("pixel {} isn't premultiplied", bad.unwrap_or(0)))?;
    Ok("toolbar only, see-through until a tool is picked, arrow/pixelate/text into the recording as drawn, partial repaints, keys don't finish or close, move/×/delete/clear/undo, draggable toolbar, premultiplied".into())
}

/// Renders the overlay into a PNG without showing a window (debug self-test).
#[cfg(debug_assertions)]
pub fn render_preview(fonts: Arc<Fonts>, screen: Screen, out: &std::path::Path) -> Result<(), String> {
    let mut ov = Editor::new(Box::new(NullHost), screen, fonts, Mode::Capture, 1.0);
    let mon = ov.monitors.first().copied().unwrap_or(ov.bounds());
    let sel = Rect::xywh(mon.l + mon.w() / 4, mon.t + mon.h() / 4, mon.w() / 2, mon.h() / 2);
    ov.sel = Some(sel);
    let (l, t) = (sel.l as f32, sel.t as f32);
    let red = PALETTE[0];
    ov.shapes = vec![
        Shape::Rect { a: (l + 40.5, t + 40.5), b: (l + 300.5, t + 180.5), color: red, width: 3.0, outline: Some(annotate::OUTLINE_WHITE) },
        Shape::Arrow { a: (l + 420.0, t + 260.0), b: (l + 310.0, t + 190.0), color: red, width: 3.0, outline: Some(annotate::OUTLINE_WHITE) },
        Shape::Ellipse { a: (l + 340.0, t + 40.0), b: (l + 520.0, t + 140.0), color: PALETTE[5], width: 3.0, outline: None },
        Shape::Marker { pts: vec![(l + 60.0, t + 230.0), (l + 260.0, t + 232.0)], color: PALETTE[2], width: 16.0 },
        Shape::Pen {
            pts: (0..40).map(|i| (l + 60.0 + i as f32 * 6.0, t + 300.0 + (i as f32 * 0.4).sin() * 20.0)).collect(),
            color: PALETTE[3],
            width: 3.0,
            outline: Some(annotate::OUTLINE_WHITE),
        },
        Shape::Text { pos: (l + 450.0, t + 280.0), text: "Hello, árvíztűrő!\nSecond line".into(), color: red, size: 22.0, outline: Some(annotate::OUTLINE_WHITE) },
        Shape::Pixelate { a: (l + 40.0, t + 340.0), b: (l + 260.0, t + 420.0), block: 10.0, seed: 7, patch: None },
        Shape::Step { pos: (l + 600.0, t + 60.0), n: 1, color: red, size: 28.0, outline: Some(annotate::OUTLINE_WHITE) },
        Shape::Step { pos: (l + 640.0, t + 60.0), n: 2, color: PALETTE[5], size: 28.0, outline: Some(annotate::OUTLINE_WHITE) },
        Shape::Step { pos: (l + 680.0, t + 60.0), n: 3, color: PALETTE[2], size: 28.0, outline: Some(annotate::OUTLINE_BLACK) },
        Shape::Step { pos: (l + 725.0, t + 60.0), n: 12, color: PALETTE[3], size: 36.0, outline: None },
    ];
    let mut shapes = std::mem::take(&mut ov.shapes);
    for s in &mut shapes {
        ov.finish_pixelate(s);
    }
    ov.shapes = shapes;
    ov.tool = Some(Tool::Arrow);
    ov.palette_open = true;
    ov.remove_for = Some(0); // pointing at the rectangle: its ×
    if let Some(lay) = ov.layout() {
        ov.hover_btn = lay.buttons.iter().find(|b| b.0 == Btn::Save).map(|b| b.0);
    }
    let all = ov.bounds();
    ov.render(&[all]);
    let png = crate::util::encode_png(ov.w, ov.h, &ov.back)?;
    std::fs::write(out, png).map_err(|e| e.to_string())
}

impl Drop for Editor {
    fn drop(&mut self) {
        // Color, sizes and outline carry over to the next capture. Live (open
        // for a whole recording) the format may have been changed in the tray
        // menu meanwhile; it can't change here.
        PREFS.with(|c| {
            let format = if self.live { c.get().format } else { self.prefs.format };
            c.set(Prefs { format, ..self.prefs })
        });
    }
}

/// A host that does nothing (self-tests).
#[cfg(debug_assertions)]
struct NullHost;

#[cfg(debug_assertions)]
impl Host for NullHost {
    fn invalidate(&mut self, _: Rect) {}
    fn set_cursor(&mut self, _: Cursor) {}
    fn set_timer(&mut self, _: usize, _: u32) {}
    fn kill_timer(&mut self, _: usize) {}
    fn capture_mouse(&mut self, _: bool) {}
    fn clipboard_text(&mut self) -> Option<String> {
        None
    }
}

#[cfg(debug_assertions)]
fn test_screen(w: i32, h: i32, pixels: Vec<u8>) -> Screen {
    let r = Rect::new(0, 0, w, h);
    Screen { w, h, pixels, monitors: vec![r], windows: Vec::new(), mouse: (0, 0), origin: (0, 0) }
}
