//! A recording session (GIF or MP4): the capture thread, the encoder thread,
//! the red frame around the recorded area, the floating control bar and the
//! window for drawing on the area while it records.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateRoundRectRgn, CreateSolidBrush, EndPaint, InvalidateRect, ScreenToClient, SetWindowRgn,
    HDC, PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, GetWindowRect, IsWindow, LoadCursorW,
    PostMessageW, RegisterClassExW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, CREATESTRUCTW,
    GWLP_USERDATA, HTCAPTION, HTCLIENT, IDC_ARROW, LWA_ALPHA, MA_NOACTIVATE, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCCREATE,
    WM_NCDESTROY, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::capture::{Dib, Grabber};
use super::live;
use crate::editor::RecordRequest;
use crate::recbar::{self, BarBtn, BarState};
use crate::recording::{self, Drawings, Format, Msg, RecInfo};
use crate::text::Fonts;
use crate::ui::Canvas;
use crate::util::{self, wide, Rect};
use super::{WM_APP_CANCEL_REC, WM_APP_REC_DONE, WM_APP_STOP_REC};

const BORDER_CLASS: &str = "ScreenCaptureRecBorder";
const BAR_CLASS: &str = "ScreenCaptureRecBar";


/// Posted to the main window (boxed, in LPARAM) when encoding ends.
pub struct RecordOutcome {
    pub id: u64,
    pub result: Result<RecInfo, String>,
}

struct Shared {
    stop: AtomicBool,
    cancel: AtomicBool,
    frames: AtomicUsize,
    processed: AtomicUsize,
    start: Instant,
    elapsed_ms: AtomicU64,
    format: Format,
}

pub struct Recording {
    pub id: u64,
    pub format: Format,
    shared: Arc<Shared>,
    borders: Vec<HWND>,
    bar: HWND,
    /// The window for drawing on the area (open while capturing).
    live: HWND,
}

pub fn register_classes(hinst: HINSTANCE) {
    unsafe {
        let cls = wide(BORDER_CLASS);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(DefWindowProcW);
        wc.hInstance = hinst;
        wc.hbrBackground = CreateSolidBrush(0x0035_39E5); // COLORREF is 0x00BBGGRR
        wc.lpszClassName = cls.as_ptr();
        RegisterClassExW(&wc);

        let cls = wide(BAR_CLASS);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(bar_proc);
        wc.hInstance = hinst;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = cls.as_ptr();
        RegisterClassExW(&wc);
    }
}

impl Recording {
    pub fn start(
        main: HWND,
        id: u64,
        req: RecordRequest,
        fps: u32,
        cursor: bool,
        fonts: Arc<Fonts>,
        out: PathBuf,
    ) -> Recording {
        let (r, format) = (req.region, req.format);
        let (cx, cy) = r.center();
        let scale = util::dpi_scale_at(cx, cy);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            frames: AtomicUsize::new(0),
            processed: AtomicUsize::new(0),
            start: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
            format,
        });
        let th = ((2.0 * scale).round() as i32).max(2);
        let borders = unsafe { create_borders(r, th) };
        let bar = unsafe { create_bar(main, r, th, scale, shared.clone(), fonts.clone()) };
        // The drawings made before recording stay editable while it runs.
        let drawings = Drawings::new(req.shapes.clone());
        let bar_rect = unsafe {
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            (!bar.is_null() && GetWindowRect(bar, &mut rc) != 0).then(|| Rect::from_win(&rc))
        };
        let live = live::open(main, r, req.shapes, drawings.clone(), fonts.clone(), bar, bar_rect);

        let (tx, rx) = mpsc::channel();
        let sh = shared.clone();
        thread::spawn(move || capture_loop(r, fps, cursor, &sh, &drawings, tx));

        let sh = shared.clone();
        let main_addr = main as usize;
        thread::spawn(move || {
            let (w, h) = (r.w(), r.h());
            let overlay = recording::burn_in(w, h, &fonts);
            let result = recording::encode(format, rx, w, h, fps, overlay, &out, &sh.cancel, &sh.processed);
            let outcome = Box::into_raw(Box::new(RecordOutcome { id, result }));
            unsafe {
                if PostMessageW(main_addr as HWND, WM_APP_REC_DONE, 0, outcome as LPARAM) == 0 {
                    drop(Box::from_raw(outcome));
                }
            }
        });

        Recording { id, format, shared, borders, bar, live }
    }

    pub fn is_capturing(&self) -> bool {
        !self.shared.stop.load(Relaxed)
    }

    /// Stops capturing; the frames already captured keep encoding.
    pub fn stop(&mut self) {
        if self.shared.stop.swap(true, Relaxed) {
            return;
        }
        self.shared.elapsed_ms.store(self.shared.start.elapsed().as_millis() as u64, Relaxed);
        self.destroy_borders();
        // Asynchronously: this may run while the app state is borrowed, and
        // the window may have the keyboard to give back.
        if !self.live.is_null() {
            unsafe { PostMessageW(self.live, WM_CLOSE, 0, 0) };
        }
        unsafe { InvalidateRect(self.bar, null(), 0) };
    }

    /// Stops and discards the recording.
    pub fn cancel(&mut self) {
        self.shared.cancel.store(true, Relaxed);
        self.shared.stop.store(true, Relaxed);
    }

    fn destroy_borders(&mut self) {
        for h in self.borders.drain(..) {
            unsafe { DestroyWindow(h) };
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Closed by `stop` unless discarded right away.
        if !self.live.is_null() && unsafe { IsWindow(self.live) } != 0 {
            unsafe { DestroyWindow(self.live) };
        }
        self.live = null_mut();
        self.destroy_borders();
        if !self.bar.is_null() {
            unsafe { DestroyWindow(self.bar) };
            self.bar = null_mut();
        }
    }
}

/// Grabs the area at `fps`, stamping each frame with the drawings on it at
/// that moment.
fn capture_loop(r: Rect, fps: u32, cursor: bool, sh: &Shared, drawings: &Drawings, tx: mpsc::Sender<Msg>) {
    let Some(mut grabber) = Grabber::new(r.w(), r.h()) else {
        let _ = tx.send(Msg::End(0));
        return;
    };
    // Give the overlay a moment to disappear from the screen.
    thread::sleep(Duration::from_millis(150));
    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut next = start;
    while !sh.stop.load(Relaxed) {
        let t = start.elapsed().as_millis() as u64;
        let px = grabber.grab(r.l, r.t, cursor);
        if tx.send(Msg::Frame(px, t, drawings.get())).is_err() {
            return; // encoder gave up
        }
        sh.frames.fetch_add(1, Relaxed);
        next += interval;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now; // fell behind; don't try to catch up with a burst
        }
    }
    let _ = tx.send(Msg::End(start.elapsed().as_millis() as u64));
}

/// Four thin click-through windows just outside the recorded area.
unsafe fn create_borders(r: Rect, th: i32) -> Vec<HWND> {
    let hinst = GetModuleHandleW(null());
    let cls = wide(BORDER_CLASS);
    [
        Rect::new(r.l - th, r.t - th, r.r + th, r.t),
        Rect::new(r.l - th, r.b, r.r + th, r.b + th),
        Rect::new(r.l - th, r.t, r.l, r.b),
        Rect::new(r.r, r.t, r.r + th, r.b),
    ]
    .iter()
    .filter_map(|b| {
        let h = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            cls.as_ptr(),
            null(),
            WS_POPUP,
            b.l,
            b.t,
            b.w(),
            b.h(),
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        if h.is_null() {
            return None;
        }
        SetLayeredWindowAttributes(h, 0, 235, LWA_ALPHA);
        SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        ShowWindow(h, SW_SHOWNOACTIVATE);
        Some(h)
    })
    .collect()
}

struct Bar {
    main: HWND,
    shared: Arc<Shared>,
    fonts: Arc<Fonts>,
    scale: f32,
    w: i32,
    h: i32,
    dib: Option<Dib>,
    hover: Option<BarBtn>,
    tracking: bool,
}

unsafe fn create_bar(main: HWND, r: Rect, th: i32, scale: f32, shared: Arc<Shared>, fonts: Arc<Fonts>) -> HWND {
    let px = |v: f32| (v * scale).round() as i32;
    let (bw, bh) = recbar::size(scale, &fonts);
    let (cx, cy) = r.center();
    let mon = util::monitor_rect_at(cx, cy);
    let gap = th + px(6.0);
    let mut y = r.b + gap;
    if y + bh > mon.b {
        y = r.t - gap - bh;
        if y < mon.t {
            // No room outside; sit inside (the bar is excluded from capture).
            y = r.b - bh - px(8.0);
        }
    }
    let x = (r.r - bw).min(mon.r - bw).max(mon.l);
    let title = wide(&format!("Recording {}", shared.format.label()));

    let bar = Box::into_raw(Box::new(Bar {
        main,
        shared,
        fonts,
        scale,
        w: bw,
        h: bh,
        dib: None,
        hover: None,
        tracking: false,
    }));
    let cls = wide(BAR_CLASS);

    let h = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        cls.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        x,
        y,
        bw,
        bh,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        bar as *const c_void,
    );
    if h.is_null() {
        return null_mut();
    }
    SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
    SetWindowRgn(h, CreateRoundRectRgn(0, 0, bw + 1, bh + 1, px(14.0), px(14.0)), TRUE);
    SetTimer(h, 1, 250, None);
    ShowWindow(h, SW_SHOWNOACTIVATE);
    h
}

impl Bar {
    fn encoding(&self) -> bool {
        self.shared.stop.load(Relaxed)
    }

    fn hit(&self, x: i32, y: i32) -> Option<BarBtn> {
        recbar::hit(self.w, self.h, self.scale, self.encoding(), x, y)
    }

    fn paint(&mut self, hdc: HDC) {
        if self.dib.is_none() {
            self.dib = Dib::new(self.w, self.h);
        }
        let state = BarState {
            encoding: self.encoding(),
            elapsed_ms: self.shared.start.elapsed().as_millis() as u64,
            frames: self.shared.frames.load(Relaxed),
            processed: self.shared.processed.load(Relaxed),
            format: self.shared.format,
        };
        let (w, h, scale, hover) = (self.w, self.h, self.scale, self.hover);
        let fonts = self.fonts.clone();
        let Some(dib) = self.dib.as_mut() else { return };
        let dc = dib.dc;
        recbar::draw(&mut Canvas::new(dib.bytes_mut(), w, h), scale, &state, hover, &fonts);
        unsafe { BitBlt(hdc, 0, 0, w, h, dc, 0, 0, SRCCOPY) };
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Bar;
    if p.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(p));
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let bar = &mut *p;
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            bar.paint(hdc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => {
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            // Anything that isn't a button drags the bar around.
            if bar.hit(pt.x, pt.y).is_some() {
                HTCLIENT as LRESULT
            } else {
                HTCAPTION as LRESULT
            }
        }
        WM_MOUSEMOVE => {
            if !bar.tracking {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                bar.tracking = true;
            }
            let hv = bar.hit(x, y);
            if hv != bar.hover {
                bar.hover = hv;
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            bar.tracking = false;
            bar.hover = None;
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONUP => {
            if let Some(b) = bar.hit(x, y) {
                let m = match b {
                    BarBtn::Stop => WM_APP_STOP_REC,
                    BarBtn::Cancel => WM_APP_CANCEL_REC,
                };
                PostMessageW(bar.main, m, 0, 0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Records a small area for real, draws an arrow on it halfway through, and
/// stops: the drawing window opens and closes with the recording, and the
/// arrow is in the last frame but not the first (debug self-test: the red
/// frame and the bar show for a moment, and the keyboard is borrowed).
#[cfg(debug_assertions)]
pub fn selftest(fonts: Arc<Fonts>, dir: &std::path::Path) -> Result<String, String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, SendMessageW, TranslateMessage, HWND_MESSAGE, MSG, PM_REMOVE, WM_KEYDOWN,
        WM_LBUTTONDOWN,
    };
    use crate::annotate::Shape;

    /// Handles window messages for `ms`; returns a finished recording if one
    /// was reported to `main`.
    unsafe fn pump(main: HWND, ms: u64) -> Option<RecordOutcome> {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.hwnd == main && msg.message == WM_APP_REC_DONE {
                    return Some(*Box::from_raw(msg.lParam as *mut RecordOutcome));
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    unsafe {
        let hinst = GetModuleHandleW(null());
        register_classes(hinst);
        live::register_class(hinst);
        let mon = util::monitor_rect_at(0, 0);
        let region = Rect::xywh(mon.l + 60, mon.t + mon.h() / 2, 320, 200);
        let out = dir.join("live_recording.gif");
        let req = RecordRequest { region, shapes: Vec::new(), format: Format::Gif };
        // Stands in for the app's main window, which hears when it's done.
        let cls = wide("STATIC");
        let main = CreateWindowExW(0, cls.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), hinst, null());
        let result = (|| -> Result<String, String> {
            let mut rec = Recording::start(main, 1, req, 10, false, fonts, out.clone());
            let live = rec.live;
            check(!live.is_null() && IsWindow(live) != 0, "no drawing window with the recording")?;
            pump(main, 600);
            // Client coordinates of the drawing window: it covers the monitor.
            let lp = |x: i32, y: i32| ((((region.t + y - mon.t) as u16 as u32) << 16) | (region.l + x - mon.l) as u16 as u32) as LPARAM;
            SendMessageW(live, WM_KEYDOWN, b'A' as usize, 0);
            SendMessageW(live, WM_LBUTTONDOWN, 1, lp(40, 40));
            SendMessageW(live, WM_MOUSEMOVE, 1, lp(280, 160));
            SendMessageW(live, WM_LBUTTONUP, 0, lp(280, 160));
            SendMessageW(live, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            let color = live::drawings_of(live).and_then(|d| match d.get().as_slice() {
                [Shape::Arrow { color, .. }] => Some(*color),
                _ => None,
            });
            let Some(color) = color else {
                drop(rec);
                return Err("the arrow didn't reach the recording's drawings".into());
            };
            pump(main, 600);
            rec.stop();
            let mut outcome = pump(main, 200);
            check(IsWindow(live) == 0, "stopping didn't close the drawing window")?;
            let t = Instant::now();
            while outcome.is_none() && t.elapsed() < Duration::from_secs(20) {
                outcome = pump(main, 100);
            }
            drop(rec);
            let info = outcome.ok_or("the recording never finished")?.result?;

            // Composite the GIF's first and last frames (later ones store only
            // what changed) and look at the middle of the arrow.
            let mut opts = gif::DecodeOptions::new();
            opts.set_color_output(gif::ColorOutput::RGBA);
            let file = std::fs::File::open(&info.path).map_err(|e| e.to_string())?;
            let mut dec = opts.read_info(file).map_err(|e| e.to_string())?;
            let w = dec.width() as usize;
            let mut canvas = vec![0u8; w * dec.height() as usize * 4];
            let mut first = None;
            while let Some(f) = dec.read_next_frame().map_err(|e| e.to_string())? {
                for y in 0..f.height as usize {
                    for x in 0..f.width as usize {
                        let s = (y * f.width as usize + x) * 4;
                        if f.buffer[s + 3] != 0 {
                            let d = ((f.top as usize + y) * w + f.left as usize + x) * 4;
                            canvas[d..d + 4].copy_from_slice(&f.buffer[s..s + 4]);
                        }
                    }
                }
                first.get_or_insert_with(|| canvas.clone());
            }
            let first = first.ok_or("the GIF has no frames")?;
            let near = |img: &[u8]| {
                let i = (100 * w + 160) * 4;
                (img[i] as i32 - color.0 as i32).abs() + (img[i + 1] as i32 - color.1 as i32).abs() + (img[i + 2] as i32 - color.2 as i32).abs() < 60
            };
            check(!near(&first), "the arrow is in the first frame, before it was drawn")?;
            check(near(&canvas), "the arrow isn't in the last frame")?;
            let _ = std::fs::remove_file(&info.path);
            Ok(format!(
                "drawing window opens and closes with it; arrow drawn halfway is in the last frame, not the first ({} frames, {:.1} s)",
                info.frames,
                info.duration_ms as f64 / 1000.0
            ))
        })();
        DestroyWindow(main);
        result
    }
}
