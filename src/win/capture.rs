//! Screen capture: screenshots through GDI, recordings through Desktop
//! Duplication with GDI as the fallback.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, ICONINFO,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::dupl::{Duplicator, Frame};
use crate::util::Rect;

/// A top-down 32-bit DIB section selected into its own memory DC.
pub struct Dib {
    pub dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u8,
    pub w: i32,
    pub h: i32,
}

impl Dib {
    pub fn new(w: i32, h: i32) -> Option<Dib> {
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            ReleaseDC(null_mut(), screen);
            if dc.is_null() {
                return None;
            }
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut c_void = null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            Some(Dib { dc, bmp, old, bits: bits as *mut u8, w, h })
        }
    }

    pub fn len(&self) -> usize {
        self.w as usize * self.h as usize * 4
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.len()) }
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.len()) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

/// Bounding box of all monitors, in physical screen coordinates.
pub fn virtual_screen() -> Rect {
    unsafe {
        Rect::xywh(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// Captures a screen rectangle as opaque BGRA.
pub fn capture(r: Rect) -> Option<Vec<u8>> {
    let dib = Dib::new(r.w(), r.h())?;
    unsafe {
        let screen = GetDC(null_mut());
        BitBlt(dib.dc, 0, 0, r.w(), r.h(), screen, r.l, r.t, SRCCOPY | CAPTUREBLT);
        ReleaseDC(null_mut(), screen);
        GdiFlush();
    }
    let mut v = dib.bytes().to_vec();
    for a in v.iter_mut().skip(3).step_by(4) {
        *a = 255;
    }
    Some(v)
}

/// First wait before trying Desktop Duplication again after it failed;
/// doubles with every failure up to [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(8);
/// Frames to wait for a new duplicator's first image before giving up on it.
const MAX_PENDING: u32 = 3;

/// Repeatedly captures the same rectangle for recordings: through Desktop
/// Duplication when it works (complete frames), otherwise through GDI.
/// Must be used on the thread that created it.
pub struct Grabber {
    dib: Dib,
    dup: Option<Duplicator>,
    /// The duplicator's image of the area, without the cursor (frames where
    /// nothing changed reuse it).
    frame: Vec<u8>,
    pending: u32,
    retry_at: Instant,
    retry_delay: Duration,
    duplicated: bool,
}

impl Grabber {
    pub fn new(w: i32, h: i32) -> Option<Grabber> {
        let dib = Dib::new(w, h)?;
        let frame = vec![0; dib.len()];
        Some(Grabber {
            dib,
            dup: None,
            frame,
            pending: 0,
            retry_at: Instant::now(),
            retry_delay: RETRY_MIN,
            duplicated: false,
        })
    }

    /// How the last frame was captured (debug self-test).
    #[cfg(debug_assertions)]
    pub fn backend(&self) -> &'static str {
        if self.duplicated {
            "Desktop Duplication"
        } else {
            "GDI"
        }
    }

    /// Returns pixels as little-endian BGRA words (alpha forced to 255).
    pub fn grab(&mut self, x: i32, y: i32, cursor: bool) -> Vec<u32> {
        self.duplicated = self.duplicate(Rect::xywh(x, y, self.dib.w, self.dib.h));
        if self.duplicated {
            self.dib.bytes_mut().copy_from_slice(&self.frame);
        }
        unsafe {
            if !self.duplicated {
                let screen = GetDC(null_mut());
                // No CAPTUREBLT here: with DWM the composed desktop already
                // includes layered windows, and the flag makes the real cursor
                // flicker when capturing many times per second.
                BitBlt(self.dib.dc, 0, 0, self.dib.w, self.dib.h, screen, x, y, SRCCOPY);
                ReleaseDC(null_mut(), screen);
            }
            if cursor {
                draw_cursor(self.dib.dc, x, y);
            }
            GdiFlush();
        }
        self.dib
            .bytes()
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255]))
            .collect()
    }

    /// Brings `frame` up to date through Desktop Duplication; `false` if this
    /// frame has to come from GDI instead.
    fn duplicate(&mut self, region: Rect) -> bool {
        if self.dup.as_ref().is_some_and(|d| d.region() != region) {
            self.dup = None;
        }
        if self.dup.is_none() {
            if Instant::now() < self.retry_at {
                return false;
            }
            self.dup = Duplicator::new(region);
            self.pending = 0;
        }
        let frame = match self.dup.as_mut() {
            Some(dup) => dup.update(&mut self.frame),
            None => Frame::Lost,
        };
        match frame {
            Frame::Ready => {
                self.pending = 0;
                self.retry_delay = RETRY_MIN;
                true
            }
            Frame::Pending if self.pending < MAX_PENDING => {
                self.pending += 1;
                false
            }
            Frame::Pending | Frame::Lost => {
                self.dup = None;
                self.retry_at = Instant::now() + self.retry_delay;
                self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);
                false
            }
        }
    }
}

unsafe fn draw_cursor(dc: HDC, ox: i32, oy: i32) {
    let mut ci: CURSORINFO = std::mem::zeroed();
    ci.cbSize = size_of::<CURSORINFO>() as u32;
    if GetCursorInfo(&mut ci) == 0 || ci.flags & CURSOR_SHOWING == 0 || ci.hCursor.is_null() {
        return;
    }
    let mut ii: ICONINFO = std::mem::zeroed();
    if GetIconInfo(ci.hCursor, &mut ii) == 0 {
        return;
    }
    let x = ci.ptScreenPos.x - ii.xHotspot as i32 - ox;
    let y = ci.ptScreenPos.y - ii.yHotspot as i32 - oy;
    DrawIconEx(dc, x, y, ci.hCursor, 0, 0, 0, null_mut(), DI_NORMAL);
    if !ii.hbmMask.is_null() {
        DeleteObject(ii.hbmMask);
    }
    if !ii.hbmColor.is_null() {
        DeleteObject(ii.hbmColor);
    }
}
