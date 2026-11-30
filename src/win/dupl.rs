//! Screen frames through DXGI Desktop Duplication, for recordings.
//!
//! GDI `BitBlt` of the screen isn't synchronized with the way GPU-drawn
//! windows (browsers, Electron apps) reach the screen, and now and then it
//! returns a frame with some of their layers missing: a one-frame flash in
//! the recording. Desktop Duplication hands over the frames DWM presents.

use std::time::{Duration, Instant};

use windows::core::{Error, Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::util::Rect;

/// How long to wait for a monitor's first image; later frames never wait.
const FIRST_FRAME_MS: u64 = 200;

/// Result of [`Duplicator::update`].
pub enum Frame {
    /// The buffer holds the current image of the region.
    Ready,
    /// A monitor hasn't delivered its first image yet.
    Pending,
    /// Duplication stopped working (display mode change, secure desktop,
    /// GPU reset): drop this duplicator and make a new one later.
    Lost,
}

/// Duplicates the monitors under one screen rectangle and keeps a BGRA image
/// of that rectangle up to date. Must stay on the thread that created it.
pub struct Duplicator {
    region: Rect,
    outputs: Vec<Output>,
}

struct Output {
    /// Part of the region on this monitor, in screen coordinates.
    area: Rect,
    /// The monitor's top-left corner in screen coordinates.
    origin: (i32, i32),
    dup: IDXGIOutputDuplication,
    ctx: ID3D11DeviceContext,
    /// CPU-readable copy of `area`.
    staging: ID3D11Texture2D,
    /// Whether this monitor has delivered an image yet.
    seen: bool,
}

impl Duplicator {
    /// `None` if a monitor under `region` can't be duplicated: remote
    /// sessions, rotated monitors, some hybrid-GPU laptops, the secure desktop.
    pub fn new(region: Rect) -> Option<Duplicator> {
        if region.is_empty() {
            return None;
        }
        unsafe { create(region).ok().flatten() }
    }

    pub fn region(&self) -> Rect {
        self.region
    }

    /// Brings `dst` (the region as top-down BGRA rows of `region.w() * 4`
    /// bytes) up to date. Parts of the region outside every monitor are left
    /// as they are.
    pub fn update(&mut self, dst: &mut [u8]) -> Frame {
        let (w, h) = (self.region.w() as usize, self.region.h() as usize);
        if dst.len() != w * h * 4 {
            return Frame::Lost;
        }
        let mut ready = true;
        for out in &mut self.outputs {
            match unsafe { out.update(self.region, dst) } {
                Ok(true) => {}
                Ok(false) => ready = false,
                Err(_) => return Frame::Lost,
            }
        }
        if ready {
            Frame::Ready
        } else {
            Frame::Pending
        }
    }
}

unsafe fn create(region: Rect) -> Result<Option<Duplicator>> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut outputs = Vec::new();
    for a in 0.. {
        let adapter = match factory.EnumAdapters1(a) {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e),
        };
        // One device per adapter, made when one of its monitors is needed.
        let mut device: Option<(ID3D11Device, ID3D11DeviceContext)> = None;
        for o in 0.. {
            let output = match adapter.EnumOutputs(o) {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e),
            };
            let desc = output.GetDesc()?;
            let d = desc.DesktopCoordinates;
            let monitor = Rect::new(d.left, d.top, d.right, d.bottom);
            let area = monitor.intersect(&region);
            if !desc.AttachedToDesktop.as_bool() || area.is_empty() {
                continue;
            }
            // Rotated monitors deliver their image unrotated; leave those to GDI.
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                return Ok(None);
            }
            let (dev, ctx) = match &device {
                Some(pair) => pair.clone(),
                None => {
                    let (mut dev, mut ctx) = (None, None);
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut dev),
                        None,
                        Some(&mut ctx),
                    )?;
                    let pair = (dev.ok_or_else(Error::empty)?, ctx.ok_or_else(Error::empty)?);
                    device = Some(pair.clone());
                    pair
                }
            };
            let dup = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev)?;
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: area.w() as u32,
                Height: area.h() as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            dev.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            let staging = staging.ok_or_else(Error::empty)?;
            outputs.push(Output { area, origin: (monitor.l, monitor.t), dup, ctx, staging, seen: false });
        }
    }
    Ok((!outputs.is_empty()).then_some(Duplicator { region, outputs }))
}

impl Output {
    /// Copies this monitor's part of the region into `dst` if the screen
    /// changed. `Ok(false)` while the first image hasn't arrived.
    unsafe fn update(&mut self, region: Rect, dst: &mut [u8]) -> Result<bool> {
        // A new duplication starts with a pointer-only frame whose image is
        // still black; the desktop follows a few milliseconds later. Until it
        // has, keep acquiring for up to FIRST_FRAME_MS.
        let deadline = Instant::now() + Duration::from_millis(FIRST_FRAME_MS);
        loop {
            let timeout = if self.seen { 0 } else { deadline.saturating_duration_since(Instant::now()).as_millis() as u32 };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout, &mut info, &mut res) {
                Ok(()) => {}
                // Nothing changed since the last frame.
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(self.seen),
                Err(e) => return Err(e),
            }
            // LastPresentTime 0 means only the pointer moved: no new image.
            let image = info.LastPresentTime != 0;
            let copied = if image { self.copy(res, region, dst) } else { Ok(()) };
            // Every acquired frame must be released, or the next acquire fails.
            let released = self.dup.ReleaseFrame();
            copied?;
            released?;
            self.seen |= image;
            if self.seen {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    unsafe fn copy(&self, res: Option<IDXGIResource>, region: Rect, dst: &mut [u8]) -> Result<()> {
        let tex: ID3D11Texture2D = res.ok_or_else(Error::empty)?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        let (x, y) = (self.area.l - self.origin.0, self.area.t - self.origin.1);
        let (w, h) = (self.area.w(), self.area.h());
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || x < 0 || y < 0 || x + w > desc.Width as i32 || y + h > desc.Height as i32 {
            // The display mode changed under us.
            return Err(DXGI_ERROR_ACCESS_LOST.into());
        }
        let src_box = D3D11_BOX { left: x as u32, top: y as u32, front: 0, right: (x + w) as u32, bottom: (y + h) as u32, back: 1 };
        self.ctx.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, &tex, 0, Some(&src_box));

        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
        let row = w as usize * 4;
        let pitch = map.RowPitch as usize;
        if map.pData.is_null() || pitch < row {
            self.ctx.Unmap(&self.staging, 0);
            return Err(Error::empty());
        }
        let stride = region.w() as usize * 4;
        let left = (self.area.l - region.l) as usize * 4;
        let top = (self.area.t - region.t) as usize;
        let src = map.pData as *const u8;
        for r in 0..h as usize {
            let line = std::slice::from_raw_parts(src.add(r * pitch), row);
            let at = (top + r) * stride + left;
            dst[at..at + row].copy_from_slice(line);
        }
        self.ctx.Unmap(&self.staging, 0);
        Ok(())
    }
}
