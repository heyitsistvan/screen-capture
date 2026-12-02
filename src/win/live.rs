//! Drawing on a recording while it runs (Windows): a see-through window over
//! the recorded area's monitors hosts the editor in live mode (the same tools
//! as when capturing). The window is left out of screen captures, so of the
//! recording; its drawings reach the frames through [`Drawings`].
//!
//! It shows the editor's frames with per-pixel transparency through
//! DirectComposition. (A layered window would be simpler, but Windows can't
//! leave those out of captures.) Clicks go through where it's fully
//! transparent, by way of a window region made from its pixels: the apps
//! underneath keep working, except on the toolbar, on drawings, and on the
//! whole area while a tool is picked (the editor makes it alpha 1 there).
//! Drawing takes the keyboard, for the editor's keys and for typing text, and
//! hands it back to the app that had it when it ends.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::Arc;

use windows::core::{Error, Interface, Result as WinResult};
use windows::Win32::Foundation::{HMODULE, HWND as WinHwnd, POINT as WinPoint, RECT as WinRect};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionSurface, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, DeleteObject, EqualRgn, ExtCreateRegion, SetWindowRgn, HRGN, RDH_RECTANGLES, RGNDATA,
    RGN_COPY, RGN_DIFF, RGN_OR,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::MK_SHIFT;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, IsWindow, KillTimer, PostMessageW, RegisterClassExW, SetForegroundWindow, SetTimer,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWLP_USERDATA, HTCLIENT, HWND_TOPMOST,
    MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE,
    WM_ACTIVATE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_RBUTTONDOWN, WM_SETCURSOR,
    WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use super::capture;
use super::{clipboard, overlay, WM_APP_OVERLAY_DONE};
use crate::annotate::Shape;
use crate::editor::{Action, Cursor, Editor, Host, Mode, Screen};
use crate::recording::Drawings;
use crate::text::Fonts;
use crate::util::{self, wide, Rect};

const CLASS: &str = "ScreenCaptureLiveDraw";

/// Areas the editor asked to repaint, presented after each message.
type Damage = Rc<RefCell<Vec<Rect>>>;

struct LiveHost {
    hwnd: HWND,
    damage: Damage,
}

impl Host for LiveHost {
    fn invalidate(&mut self, r: Rect) {
        self.damage.borrow_mut().push(r);
    }

    fn set_cursor(&mut self, c: Cursor) {
        overlay::set_cursor(c);
    }

    fn set_timer(&mut self, id: usize, ms: u32) {
        unsafe { SetTimer(self.hwnd, id, ms, None) };
    }

    fn kill_timer(&mut self, id: usize) {
        unsafe { KillTimer(self.hwnd, id) };
    }

    fn capture_mouse(&mut self, on: bool) {
        unsafe {
            if on {
                SetCapture(self.hwnd);
            } else {
                ReleaseCapture();
            }
        }
    }

    fn clipboard_text(&mut self) -> Option<String> {
        clipboard::get_text(self.hwnd)
    }
}

/// Per-window state, owned through GWLP_USERDATA.
struct Shell {
    editor: Box<Editor>,
    damage: Damage,
    main: HWND,
    /// The recording bar: kept above this window, so it stays clickable over
    /// an area that's catching the mouse.
    bar: HWND,
    /// Shows the editor's frames.
    out: Compositor,
    /// Where the window takes clicks: where it isn't fully transparent.
    hit: HitRegion,
    /// The recorded area, in screen coordinates.
    region: Rect,
    /// Screen position of the window's (0, 0).
    origin: (i32, i32),
    drawings: Drawings,
    /// Whether the window took the keyboard (it does while drawing), and the
    /// window to give it back to.
    focused: bool,
    give_back: HWND,
    tracking: bool,
    high_surrogate: Option<u16>,
    /// Failures to show frames (checked by the self-test).
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    present_errors: u32,
}

pub fn register_class(hinst: HINSTANCE) {
    let cls = wide(CLASS);
    unsafe {
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls.as_ptr();
        RegisterClassExW(&wc);
    }
}

/// Opens the drawing window for a recording of `region` (screen
/// coordinates), with `shapes` (relative to it) already drawn. Changes go to
/// `drawings`. The toolbar keeps clear of the recording `bar`. Returns null on
/// failure (the recording then just has no live drawing).
pub fn open(main: HWND, region: Rect, shapes: Vec<Shape>, drawings: Drawings, fonts: Arc<Fonts>, bar: HWND, bar_rect: Option<Rect>) -> HWND {
    // The monitors the area is on: room for the toolbar, palette and
    // tooltips next to it.
    let monitors: Vec<Rect> = overlay::enum_monitors().into_iter().filter(|m| !m.intersect(&region).is_empty()).collect();
    let area = monitors.iter().fold(region, |a, m| a.union(m));
    unsafe {
        let cls = wide(CLASS);
        let title = wide("Screen Capture drawing");
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            area.l,
            area.t,
            area.w(),
            area.h(),
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            return null_mut();
        }
        // It must stay out of the recording (the toolbar, the area catching
        // the mouse); without that (Windows 10 before version 2004) there's no
        // drawing while recording.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
            DestroyWindow(hwnd);
            return null_mut();
        }
        let Ok(out) = Compositor::new(hwnd, area.w(), area.h()) else {
            DestroyWindow(hwnd);
            return null_mut();
        };

        let mut cur = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cur);
        let screen = Screen {
            w: area.w(),
            h: area.h(),
            pixels: Vec::new(),
            monitors: monitors.iter().map(|m| m.offset(-area.l, -area.t)).collect(),
            windows: Vec::new(),
            mouse: (cur.x - area.l, cur.y - area.t),
            origin: (area.l, area.t),
        };
        let damage = Damage::default();
        let host = LiveHost { hwnd, damage: damage.clone() };
        let (cx, cy) = region.center();
        let mut editor = Editor::new(Box::new(host), screen, fonts, Mode::Live, util::dpi_scale_at(cx, cy));
        editor.set_avoid(bar_rect.map(|r| r.offset(-area.l, -area.t)));
        editor.preset(region.offset(-area.l, -area.t), shapes);

        let shell = Box::new(Shell {
            editor,
            damage,
            main,
            bar,
            out,
            hit: HitRegion::new(),
            region,
            origin: (area.l, area.t),
            drawings,
            focused: false,
            give_back: null_mut(),
            tracking: false,
            high_surrogate: None,
            present_errors: 0,
        });
        let p = Box::into_raw(shell);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, p as isize);
        present(&mut *p, hwnd, true);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        keep_bar_above(&*p);
        hwnd
    }
}

/// The window's state, unless it's been destroyed (e.g. during a modal
/// dialog, when the recording stops).
unsafe fn shell<'a>(hwnd: HWND) -> Option<&'a mut Shell> {
    if IsWindow(hwnd) == 0 {
        return None;
    }
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Shell).as_mut()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Shell;
    // WM_CAPTURECHANGED comes synchronously from ReleaseCapture inside the
    // editor's own handlers; don't re-enter it for that.
    if p.is_null() || msg == WM_CAPTURECHANGED {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let shell = Box::from_raw(p);
        let main = shell.main;
        drop(shell); // the editor keeps its color, sizes and outline for next time
        // Like the editor closing: the outline setting gets saved.
        PostMessageW(main, WM_APP_OVERLAY_DONE, hwnd as WPARAM, 0);
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_CLOSE {
        DestroyWindow(hwnd);
        return 0;
    }
    let (res, action) = handle(&mut *p, hwnd, msg, wp, lp);
    if let Some(a) = action {
        perform(hwnd, a);
    }
    // Only after input and timers: activation changes made by `sync` itself
    // come back here (and aren't handled).
    if res.is_some() && msg != WM_DESTROY {
        if let Some(s) = shell(hwnd) {
            sync(s, hwnd);
        }
    }
    res.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp))
}

unsafe fn handle(s: &mut Shell, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, Option<Action>) {
    match msg {
        // Clicks never activate the window; drawing takes the keyboard on
        // purpose (see `sync`).
        WM_MOUSEACTIVATE => (Some(MA_NOACTIVATE as LRESULT), None),
        WM_SETCURSOR if (lp & 0xFFFF) as u32 == HTCLIENT => {
            s.editor.update_cursor();
            (Some(1), None)
        }
        WM_MOUSEMOVE => {
            if !s.tracking {
                // Hover ends where the window turns see-through.
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                s.tracking = true;
            }
            let (x, y) = overlay::lparam_xy(lp);
            s.editor.on_move(x, y, wp & MK_SHIFT as usize != 0);
            (Some(0), None)
        }
        WM_MOUSELEAVE => {
            s.tracking = false;
            s.editor.on_leave();
            (Some(0), None)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = overlay::lparam_xy(lp);
            let (sx, sy) = (x + s.origin.0, y + s.origin.1);
            if s.region.contains(sx, sy) {
                // What's under the press now, for the automatic outline:
                // nearby only, as grabbing a large area would hold up the
                // stroke. Pixelate needs all of it.
                let near = Rect::new(sx - NEAR, sy - NEAR, sx + NEAR, sy + NEAR);
                grab_backdrop(s, if s.editor.pixelating() { s.region } else { near });
            }
            (Some(0), s.editor.on_down(x, y, false))
        }
        WM_LBUTTONUP => {
            let (x, y) = overlay::lparam_xy(lp);
            if s.editor.pixelating() {
                // The pixelate is made from what's on screen as it's let go.
                grab_backdrop(s, s.region);
            }
            (Some(0), s.editor.on_up(x, y))
        }
        WM_RBUTTONDOWN => (Some(0), s.editor.on_right()),
        WM_MOUSEWHEEL => {
            s.editor.on_wheel(((wp >> 16) & 0xFFFF) as i16 as i32);
            (Some(0), None)
        }
        WM_KEYDOWN => (Some(0), s.editor.on_key(wp as u16, overlay::mods())),
        WM_CHAR => {
            let c = wp as u16;
            if (0xD800..0xDC00).contains(&c) {
                s.high_surrogate = Some(c);
            } else {
                let ch = if (0xDC00..0xE000).contains(&c) {
                    s.high_surrogate.take().and_then(|hi| char::decode_utf16([hi, c]).next()?.ok())
                } else {
                    char::from_u32(c as u32)
                };
                if let Some(ch) = ch {
                    s.editor.on_char(ch);
                }
            }
            (Some(0), None)
        }
        WM_TIMER => {
            s.editor.on_timer(wp);
            (Some(0), None)
        }
        WM_ACTIVATE if (wp & 0xFFFF) as u32 == WA_INACTIVE => {
            // Another app took the keyboard (not our own color dialog): stop
            // drawing, so the area lets clicks through to it again.
            if s.focused && !ours(lp as HWND) {
                s.focused = false;
                s.give_back = null_mut();
                s.editor.release();
            }
            (Some(0), None)
        }
        WM_DESTROY => {
            if s.focused && IsWindow(s.give_back) != 0 {
                SetForegroundWindow(s.give_back);
            }
            (Some(0), None)
        }
        // Spanning monitors with different DPIs must not resize us.
        WM_DPICHANGED => (Some(0), None),
        _ => (None, None),
    }
}

/// Carries out what the editor asks for. Live, only the color pickers: modal
/// dialogs, during which the window can be destroyed.
unsafe fn perform(hwnd: HWND, action: Action) {
    let Some(s) = shell(hwnd) else { return };
    match action {
        Action::ChooseColor => {
            let cur = s.editor.color();
            let picked = overlay::choose_color(hwnd, cur);
            if let (Some(s), Some(c)) = (shell(hwnd), picked) {
                s.editor.set_color(c);
            }
        }
        Action::ChooseOutlineColor => {
            let cur = s.editor.outline_custom();
            let picked = overlay::choose_color(hwnd, cur);
            if let (Some(s), Some(c)) = (shell(hwnd), picked) {
                s.editor.set_custom_outline(c);
            }
        }
        _ => {}
    }
}

/// After every message: passes changed drawings to the recording, takes or
/// gives back the keyboard as drawing starts or ends, and presents.
unsafe fn sync(s: &mut Shell, hwnd: HWND) {
    if s.editor.layer_changed() {
        s.drawings.set(s.editor.live_layer());
    }
    let drawing = s.editor.drawing();
    if drawing && !s.focused {
        let fg = GetForegroundWindow();
        s.give_back = if ours(fg) { null_mut() } else { fg };
        s.focused = true;
        overlay::force_foreground(hwnd);
        // Becoming active brought this window to the top.
        keep_bar_above(s);
    } else if !drawing && s.focused {
        s.focused = false;
        let back = std::mem::replace(&mut s.give_back, null_mut());
        if !back.is_null() && IsWindow(back) != 0 && GetForegroundWindow() == hwnd {
            SetForegroundWindow(back);
        }
    }
    present(s, hwnd, false);
}

/// Half the size of the screen grabbed around a press (physical pixels).
const NEAR: i32 = 320;

/// Hands the editor the screen under `r` (screen coordinates, kept inside
/// the area). This window is left out of screen captures, so it's what's
/// underneath.
fn grab_backdrop(s: &mut Shell, r: Rect) {
    let r = r.intersect(&s.region);
    if r.is_empty() {
        return;
    }
    if let Some(px) = capture::capture(r) {
        s.editor.set_backdrop(px, r.offset(-s.origin.0, -s.origin.1));
    }
}

fn ours(h: HWND) -> bool {
    if h.is_null() {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    pid == unsafe { GetCurrentProcessId() }
}

unsafe fn keep_bar_above(s: &Shell) {
    if !s.bar.is_null() && IsWindow(s.bar) != 0 {
        SetWindowPos(s.bar, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// Renders what the editor asked to repaint, shows it, and updates where
/// the window takes clicks (`all`: the whole window, the first time).
unsafe fn present(s: &mut Shell, hwnd: HWND, all: bool) {
    let (w, h) = s.editor.size();
    let bounds = Rect::new(0, 0, w, h);
    let mut damage = std::mem::take(&mut *s.damage.borrow_mut());
    if all {
        damage.push(bounds);
    }
    let damage: Vec<Rect> = damage.iter().map(|r| r.intersect(&bounds)).filter(|r| !r.is_empty()).collect();
    if damage.is_empty() {
        return;
    }
    s.editor.render(&damage);
    let back = s.editor.back();
    // One update of the rectangle around it all (what's in between is
    // unchanged in the back buffer, so still right).
    let dirty = damage.iter().skip(1).fold(damage[0], |a, r| a.union(r));
    if s.out.update(back, w, dirty).is_err() {
        s.present_errors += 1;
    }
    s.hit.update(hwnd, back, w, &damage);
}

/// Shows premultiplied BGRA frames in a window with per-pixel transparency.
struct Compositor {
    device: IDCompositionDevice,
    surface: IDCompositionSurface,
    ctx: ID3D11DeviceContext,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
}

impl Compositor {
    unsafe fn new(hwnd: HWND, w: i32, h: i32) -> WinResult<Compositor> {
        // The graphics card, or the software renderer where there's none
        // (e.g. some remote sessions).
        let make = |kind: D3D_DRIVER_TYPE| {
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .map(|_| (dev, ctx))
        };
        let (dev, ctx) = make(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| make(D3D_DRIVER_TYPE_WARP))?;
        let (dev, ctx) = (dev.ok_or_else(Error::empty)?, ctx.ok_or_else(Error::empty)?);
        let device: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>()?)?;
        let target = device.CreateTargetForHwnd(WinHwnd(hwnd), true)?;
        let visual = device.CreateVisual()?;
        let surface =
            device.CreateSurface(w as u32, h as u32, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
        visual.SetContent(&surface)?;
        target.SetRoot(&visual)?;
        Ok(Compositor { device, surface, ctx, _target: target, _visual: visual })
    }

    /// Shows rectangle `r` of `px` (premultiplied BGRA rows, `w` pixels).
    unsafe fn update(&self, px: &[u8], w: i32, r: Rect) -> WinResult<()> {
        let rc = WinRect { left: r.l, top: r.t, right: r.r, bottom: r.b };
        let mut at = WinPoint::default();
        let tex: ID3D11Texture2D = self.surface.BeginDraw(Some(&rc), &mut at)?;
        let bx = D3D11_BOX {
            left: at.x as u32,
            top: at.y as u32,
            front: 0,
            right: (at.x + r.w()) as u32,
            bottom: (at.y + r.h()) as u32,
            back: 1,
        };
        let first = ((r.t * w + r.l) * 4) as usize;
        self.ctx.UpdateSubresource(&tex, 0, Some(&bx), px[first..].as_ptr() as *const c_void, (w * 4) as u32, 0);
        self.surface.EndDraw()?;
        self.device.Commit()
    }
}

/// The window region: where the window isn't fully transparent, so takes
/// clicks. Kept up to date where frames change.
struct HitRegion {
    rgn: HRGN,
    /// What the window has now.
    applied: HRGN,
}

impl HitRegion {
    unsafe fn new() -> HitRegion {
        HitRegion { rgn: CreateRectRgn(0, 0, 0, 0), applied: CreateRectRgn(0, 0, 0, 0) }
    }

    /// Redoes the region inside the `damage` rectangles of frame `px`.
    unsafe fn update(&mut self, hwnd: HWND, px: &[u8], w: i32, damage: &[Rect]) {
        for r in damage {
            let old = CreateRectRgn(r.l, r.t, r.r, r.b);
            let new = region_of(&opaque_rects(px, w, *r), *r);
            CombineRgn(self.rgn, self.rgn, old, RGN_DIFF);
            CombineRgn(self.rgn, self.rgn, new, RGN_OR);
            DeleteObject(old);
            DeleteObject(new);
        }
        if EqualRgn(self.rgn, self.applied) == 0 {
            CombineRgn(self.applied, self.rgn, null_mut(), RGN_COPY);
            let copy = CreateRectRgn(0, 0, 0, 0);
            CombineRgn(copy, self.rgn, null_mut(), RGN_COPY);
            SetWindowRgn(hwnd, copy, 0); // the window owns `copy` now
        }
    }
}

impl Drop for HitRegion {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.rgn);
            DeleteObject(self.applied);
        }
    }
}

/// The parts of rectangle `r` of `px` (BGRA rows, `w` pixels) that aren't
/// fully transparent, as rectangles: runs of each row, with rows that match
/// the one above merged into it.
fn opaque_rects(px: &[u8], w: i32, r: Rect) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::new();
    let (mut above, mut open): (Vec<(i32, i32)>, Vec<usize>) = (Vec::new(), Vec::new());
    let mut runs = Vec::new();
    for y in r.t..r.b {
        let row = &px[((y * w) * 4) as usize..((y * w + w) * 4) as usize];
        let solid = |x: i32| row[(x * 4 + 3) as usize] != 0;
        runs.clear();
        let mut x = r.l;
        while x < r.r {
            if solid(x) {
                let from = x;
                while x < r.r && solid(x) {
                    x += 1;
                }
                runs.push((from, x));
            } else {
                x += 1;
            }
        }
        if runs == above {
            for &i in &open {
                out[i].b = y + 1;
            }
        } else {
            open.clear();
            for &(a, b) in &runs {
                open.push(out.len());
                out.push(Rect::new(a, y, b, y + 1));
            }
            above.clone_from(&runs);
        }
    }
    out
}

/// A GDI region made of `rects` (within `bound`).
unsafe fn region_of(rects: &[Rect], bound: Rect) -> HRGN {
    if rects.is_empty() {
        return CreateRectRgn(0, 0, 0, 0);
    }
    // RGNDATA: a header (size, type, count, bytes of rectangles, bounds),
    // then the rectangles.
    let mut data: Vec<i32> = Vec::with_capacity(8 + rects.len() * 4);
    data.extend([32, RDH_RECTANGLES as i32, rects.len() as i32, (rects.len() * 16) as i32]);
    data.extend([bound.l, bound.t, bound.r, bound.b]);
    for r in rects {
        data.extend([r.l, r.t, r.r, r.b]);
    }
    let rgn = ExtCreateRegion(null(), (data.len() * 4) as u32, data.as_ptr() as *const RGNDATA);
    if rgn.is_null() {
        // Too complex: take clicks on the whole rectangle rather than none.
        CreateRectRgn(bound.l, bound.t, bound.r, bound.b)
    } else {
        rgn
    }
}

/// The drawings handle of a drawing window (debug self-tests).
#[cfg(debug_assertions)]
pub fn drawings_of(hwnd: HWND) -> Option<Drawings> {
    unsafe { shell(hwnd).map(|s| s.drawings.clone()) }
}

/// Opens real drawing windows and drives them with window messages: clicks
/// pass through until a tool is picked, then the area takes them, drawings
/// reach the recording, the keyboard goes back where it was; and how long
/// repainting takes over a whole monitor (debug self-test: the toolbar shows
/// for a moment, and the keyboard is borrowed).
#[cfg(debug_assertions)]
pub fn selftest(fonts: Arc<Fonts>) -> Result<String, String> {
    use std::time::Instant;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetAncestor, GetClassNameW, GetWindowDisplayAffinity, PeekMessageW, SendMessageW,
        TranslateMessage, WindowFromPoint, GA_ROOT, MSG, PM_REMOVE,
    };
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    unsafe {
        register_class(GetModuleHandleW(null()));
        let mon = util::monitor_rect_at(0, 0);
        let window_at = |x: i32, y: i32| {
            let h = WindowFromPoint(POINT { x, y });
            if h.is_null() { h } else { GetAncestor(h, GA_ROOT) }
        };
        // Window messages take client coordinates.
        let client = |hwnd: HWND, x: i32, y: i32| -> LPARAM {
            let (ox, oy) = shell(hwnd).map_or((0, 0), |s| s.origin);
            ((((y - oy) as u16 as u32) << 16) | (x - ox) as u16 as u32) as LPARAM
        };
        let errors = |hwnd: HWND| shell(hwnd).map_or(0, |s| s.present_errors);
        // The keyboard moves to another app's window asynchronously, as the
        // app's message loop runs: wait up to a second for it to get there.
        let foreground_becomes = |target: HWND| {
            let t = Instant::now();
            while GetForegroundWindow() != target && t.elapsed().as_millis() < 1000 {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            GetForegroundWindow() == target
        };

        // A small area in a corner.
        let region = Rect::xywh(mon.l + 40, mon.b - 240, 240, 160);
        let drawings = Drawings::default();
        let before = GetForegroundWindow();
        let hwnd = open(null_mut(), region, Vec::new(), drawings.clone(), fonts.clone(), null_mut(), None);
        check(!hwnd.is_null(), "couldn't create the drawing window")?;
        let (cx, cy) = region.center();
        let result = (|| -> Result<(), String> {
            check(window_at(cx, cy) != hwnd, "the area takes clicks without a tool")?;
            SendMessageW(hwnd, WM_KEYDOWN, b'A' as usize, 0);
            check(window_at(cx, cy) == hwnd, "the area doesn't take clicks with a tool picked")?;
            check(foreground_becomes(hwnd), "drawing didn't take the keyboard")?;
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, client(hwnd, region.l + 20, region.t + 20));
            SendMessageW(hwnd, WM_MOUSEMOVE, 1, client(hwnd, region.l + 70, region.t + 55));
            let drawn = matches!(drawings.get().as_slice(), [Shape::Arrow { a, .. }] if *a == (20.5, 20.5));
            check(drawn, "the arrow being drawn didn't reach the recording")?;
            SendMessageW(hwnd, WM_MOUSEMOVE, 1, client(hwnd, region.l + 120, region.t + 90));
            SendMessageW(hwnd, WM_LBUTTONUP, 0, client(hwnd, region.l + 120, region.t + 90));
            check(drawings.get().len() == 1, "the finished arrow isn't in the recording")?;
            SendMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            check(window_at(cx, cy) != hwnd, "the area still takes clicks after Esc")?;
            check(window_at(region.l + 70, region.t + 55) == hwnd, "the arrow doesn't take clicks (to move it)")?;
            if !before.is_null() && !foreground_becomes(before) {
                let now = GetForegroundWindow();
                let name = |h: HWND| {
                    let mut buf = [0u16; 64];
                    let n = GetClassNameW(h, buf.as_mut_ptr(), 64).max(0) as usize;
                    String::from_utf16_lossy(&buf[..n])
                };
                let who = if now == hwnd { "this window".to_string() } else { format!("a {} window", name(now)) };
                return Err(format!("the keyboard wasn't given back to the {} window: {who} has it", name(before)));
            }
            // Pointing at the arrow shows its ×, which takes clicks and takes
            // the arrow out of the recording.
            SendMessageW(hwnd, WM_MOUSEMOVE, 0, client(hwnd, region.l + 70, region.t + 55));
            let at = shell(hwnd).and_then(|s| Some((s.editor.remove_button_at()?, s.origin)));
            let ((bx, by), (ox, oy)) = at.ok_or("pointing at the arrow shows no ×")?;
            let (bx, by) = (bx + ox, by + oy);
            check(window_at(bx, by) == hwnd, "the × doesn't take clicks")?;
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, client(hwnd, bx, by));
            SendMessageW(hwnd, WM_LBUTTONUP, 0, client(hwnd, bx, by));
            check(drawings.get().is_empty(), "the × didn't take the arrow out of the recording")?;
            check(errors(hwnd) == 0, "showing frames failed")?;
            Ok(())
        })();
        DestroyWindow(hwnd);
        result?;

        // A whole monitor: picking a tool repaints all of it; drawing only
        // around the stroke.
        let hwnd = open(null_mut(), mon, Vec::new(), Drawings::default(), fonts, null_mut(), None);
        check(!hwnd.is_null(), "couldn't create a full-screen drawing window")?;
        let mut affinity = 0u32;
        GetWindowDisplayAffinity(hwnd, &mut affinity);
        let t = Instant::now();
        SendMessageW(hwnd, WM_KEYDOWN, b'P' as usize, 0);
        let full = t.elapsed();
        let (x0, y0) = (mon.l + mon.w() / 3, mon.t + mon.h() / 3);
        let t = Instant::now();
        SendMessageW(hwnd, WM_LBUTTONDOWN, 1, client(hwnd, x0, y0));
        let press = t.elapsed();
        let t = Instant::now();
        let moves = 60;
        for i in 1..=moves {
            let a = i as f32 * 0.2;
            let (x, y) = (x0 + (a.cos() * i as f32 * 3.0) as i32, y0 + (a.sin() * i as f32 * 3.0) as i32);
            SendMessageW(hwnd, WM_MOUSEMOVE, 1, client(hwnd, x, y));
        }
        let per_move = t.elapsed() / moves;
        SendMessageW(hwnd, WM_LBUTTONUP, 0, client(hwnd, x0, y0));
        // Left out of screen captures (so of recordings) with the toolbar and
        // the stroke showing. Compared once the keyboard is back, as the app
        // that had it looks different while it's inactive.
        SendMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        std::thread::sleep(std::time::Duration::from_millis(250));
        let with = capture::capture(mon);
        let errs = errors(hwnd);
        DestroyWindow(hwnd);
        std::thread::sleep(std::time::Duration::from_millis(250));
        let without = capture::capture(mon);
        check(errs == 0, "showing frames failed full screen")?;
        check(affinity == WDA_EXCLUDEFROMCAPTURE, "the drawing window isn't excluded from capture")?;
        let (Some(with), Some(without)) = (with, without) else { return Err("couldn't capture the screen".into()) };
        let differ = with.chunks_exact(4).zip(without.chunks_exact(4)).filter(|(a, b)| a != b).count();
        let pct = differ as f64 * 100.0 / (with.len() / 4) as f64;
        check(pct < 5.0, &format!("screen captures show the drawing window ({pct:.1}% of pixels differ)"))?;
        Ok(format!(
            "clicks through until a tool is picked, arrow into the recording, keyboard given back, × removes, not in captures \
             ({pct:.2}% changed); {}x{}: tool {full:?}, press {press:?}, pen {per_move:?} per move",
            mon.w(),
            mon.h()
        ))
    }
}
