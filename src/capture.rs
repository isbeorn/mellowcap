//! Monitor enumeration and still capture of the desktop at native precision.

use crate::gpu::{Gpu, Pixels, Readback, Samples, Source, srv};
use crate::hdr::{self, Hdr};
use crate::image::{self, Image, Picture};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, HMONITOR};
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::*;
use windows::core::*;

#[derive(Clone)]
pub struct Monitor {
    pub handle: HMONITOR,
    /// Position on the virtual desktop in physical pixels.
    pub rect: RECT,
    pub dpi: u32,
    pub primary: bool,
    /// The desktop on this monitor is composed in scRGB (HDR or auto colour management).
    pub hdr: bool,
    /// scRGB value of SDR white.
    pub white: f32,
    output: IDXGIOutput6,
    adapter_luid: LUID,
    rotated: bool,
}

impl Monitor {
    pub fn is_on(&self, gpu: &Gpu) -> bool {
        self.adapter_luid.LowPart == gpu.adapter_luid.LowPart && self.adapter_luid.HighPart == gpu.adapter_luid.HighPart
    }
    /// Whether desktop duplication works. Everything else can take long.
    pub fn is_fast(&self, gpu: &Gpu) -> bool {
        self.is_on(gpu) && !self.rotated
    }
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left) as u32
    }
    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top) as u32
    }
    pub fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }
    /// Refreshes per second, rounded down.
    pub fn refresh_rate(&self) -> Option<u32> {
        let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        unsafe {
            let name = self.output.GetDesc1().ok()?.DeviceName;
            let found = EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool();
            // 0 and 1 stand for the default of the hardware.
            (found && mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
        }
    }
}

/// Position, width and height.
type Region = (i32, i32, u32, u32);

/// A frozen monitor image that lives on the GPU.
pub struct Frame {
    pub monitor: Monitor,
    pub tex: ID3D11Texture2D,
    pub view: ID3D11ShaderResourceView,
    /// The texture holds scRGB floats rather than encoded 8-bit SDR.
    pub float: bool,
}

pub fn monitors() -> Result<Vec<Monitor>> {
    let whites = sdr_white_levels();
    let mut list = Vec::new();
    unsafe {
        // Factories go stale on display changes, so always use a new one.
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            let adapter_luid = adapter.GetDesc1()?.AdapterLuid;
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                let Ok(output) = output.cast::<IDXGIOutput6>() else { continue };
                let desc = output.GetDesc1()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let (mut dx, mut dy) = (96, 96);
                let _ = GetDpiForMonitor(desc.Monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
                let white = whites.iter().find(|(name, _)| *name == desc.DeviceName).map(|w| w.1);
                let r = desc.DesktopCoordinates;
                list.push(Monitor {
                    handle: desc.Monitor,
                    rect: r,
                    dpi: dx,
                    primary: r.left == 0 && r.top == 0,
                    hdr: desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 || desc.BitsPerColor > 8 && white.is_some_and(|w| w > 1.001),
                    white: white.unwrap_or(1.0),
                    output,
                    adapter_luid,
                    rotated: !matches!(desc.Rotation, DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED),
                });
            }
        }
    }
    if list.is_empty() { Err(Error::from(DXGI_ERROR_NOT_FOUND)) } else { Ok(list) }
}

/// SDR white per GDI device name, as an scRGB value (1.0 = 80 nits).
fn sdr_white_levels() -> Vec<([u16; 32], f32)> {
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None)
            .is_err()
        {
            return out;
        }
        for p in &paths[..np as usize] {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut name.header) == 0
                && DisplayConfigGetDeviceInfo(&mut level.header) == 0
                && level.SDRWhiteLevel > 0
            {
                out.push((name.viewGdiDeviceName, level.SDRWhiteLevel as f32 / 1000.0));
            }
        }
    }
    out
}

/// Freezes one monitor.
pub fn grab(gpu: &Gpu, monitor: &Monitor) -> Result<Frame> {
    finish_grab(gpu, monitor, duplicate(gpu, monitor))
}

/// Starts desktop duplication, the fastest way to read the screen. The first frame arrives
/// with the next composition of that monitor.
fn duplicate(gpu: &Gpu, monitor: &Monitor) -> Result<IDXGIOutputDuplication> {
    if !monitor.is_fast(gpu) {
        return Err(Error::from(DXGI_ERROR_UNSUPPORTED));
    }
    let formats: &[DXGI_FORMAT] = if monitor.hdr {
        &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]
    } else {
        &[DXGI_FORMAT_B8G8R8A8_UNORM]
    };
    unsafe { monitor.output.DuplicateOutput1(&gpu.d3d, 0, formats) }
}

/// Windows.Graphics.Capture covers rotated monitors, monitors on another GPU and
/// duplication failures.
fn finish_grab(gpu: &Gpu, monitor: &Monitor, dup: Result<IDXGIOutputDuplication>) -> Result<Frame> {
    dup.and_then(|d| acquire(gpu, monitor, &d)).or_else(|e| {
        if e.code() != DXGI_ERROR_UNSUPPORTED {
            crate::log!("duplication failed, using graphics capture: {e}");
        }
        graphics_capture(gpu, monitor)
    })
}

fn acquire(gpu: &Gpu, monitor: &Monitor, dup: &IDXGIOutputDuplication) -> Result<Frame> {
    unsafe {
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match dup.AcquireNextFrame(50, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT && Instant::now() < deadline => continue,
                Err(e) => return Err(e),
            }
            // A pointer-only update carries no desktop image yet.
            if info.LastPresentTime == 0 && Instant::now() < deadline {
                dup.ReleaseFrame()?;
                continue;
            }
            let desktop: ID3D11Texture2D = resource.unwrap().cast()?;
            let frame = copy_frame(gpu, monitor, &desktop);
            let _ = dup.ReleaseFrame();
            return frame;
        }
    }
}

pub fn copy_frame(gpu: &Gpu, monitor: &Monitor, desktop: &ID3D11Texture2D) -> Result<Frame> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        desktop.GetDesc(&mut desc);
        let bind = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        let tex = crate::layers::picture_texture(gpu, desc.Width, desc.Height, desc.Format)
            .or_else(|_| gpu.texture(desc.Width, desc.Height, desc.Format, bind))?;
        gpu.ctx.CopyResource(&tex, desktop);
        if monitor.hdr {
            gpu.prepare_samples();
        }
        let view = srv(&gpu.d3d, &tex)?;
        Ok(Frame { monitor: monitor.clone(), tex, view, float: desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT })
    }
}

pub fn winrt_device(d3d: &ID3D11Device) -> Result<IDirect3DDevice> {
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)?.cast() }
}

/// Creates a capture session for a monitor. The caller starts it.
pub fn capture_session(
    d3d: &ID3D11Device,
    monitor: &Monitor,
    cursor: bool,
    buffers: i32,
) -> Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession)> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor.handle)? };
    let format =
        if monitor.hdr { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized };
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device(d3d)?, format, buffers, item.Size()?)?;
    let session = pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsCursorCaptureEnabled(cursor);
    let _ = session.SetIsBorderRequired(false);
    Ok((pool, session))
}

pub fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    unsafe { access.GetInterface() }
}

fn graphics_capture(gpu: &Gpu, monitor: &Monitor) -> Result<Frame> {
    let (pool, session) = capture_session(&gpu.d3d, monitor, false, 1)?;
    session.StartCapture()?;
    let deadline = Instant::now() + Duration::from_millis(1000);
    let frame = loop {
        if let Ok(frame) = pool.TryGetNextFrame() {
            break copy_frame(gpu, monitor, &frame_texture(&frame)?);
        }
        if Instant::now() > deadline {
            break Err(Error::from(DXGI_ERROR_WAIT_TIMEOUT));
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let _ = session.Close();
    let _ = pool.Close();
    frame
}

/// A capture of all monitors that has started but still waits for their pictures.
pub struct Pending(Vec<(Monitor, Result<IDXGIOutputDuplication>)>);

/// Starts to freeze every monitor.
pub fn start_all(gpu: &Gpu, monitors: &[Monitor]) -> Pending {
    // All monitors start before the first one is read, so that their waits overlap.
    Pending(monitors.iter().map(|m| (m.clone(), duplicate(gpu, m))).collect())
}

impl Pending {
    /// Waits for the pictures, in the order of the monitors. Fails only if there are none at all.
    pub fn finish(self, gpu: &Gpu) -> Result<Vec<Option<Frame>>> {
        let mut last = Error::empty();
        let mut frames = Vec::new();
        for (m, dup) in self.0 {
            frames.push(finish_grab(gpu, &m, dup).inspect_err(|e| {
                crate::log!("capture failed: {e}");
                last = e.clone();
            }).ok());
        }
        if frames.iter().all(Option::is_none) { Err(last) } else { Ok(frames) }
    }
}

/// Freezes every monitor. Monitors that cannot be captured are left out.
pub fn grab_all(gpu: &Gpu) -> Result<Vec<Frame>> {
    Ok(start_all(gpu, &monitors()?).finish(gpu)?.into_iter().flatten().collect())
}

impl Frame {
    fn source(&self, (x, y, w, h): Region) -> Source<'_> {
        Source { view: &self.view, x, y, w, h, white: Some(self.monitor.white) }
    }

    /// Starts to convert a region to SDR and to read it back.
    fn read_back(&self, gpu: &Gpu, region: Region) -> Result<Readback> {
        let (x, y, w, h) = region;
        if self.float {
            let sdr = gpu.to_sdr(self.source(region))?;
            return gpu.read_back(&sdr, DXGI_FORMAT_B8G8R8A8_UNORM, (0, 0, w, h));
        }
        gpu.read_back(&self.tex, DXGI_FORMAT_B8G8R8A8_UNORM, (x as u32, y as u32, w, h))
    }

    /// Converts a region (monitor-local pixels) to SDR and reads it back.
    pub fn read_sdr(&self, gpu: &Gpu, x: i32, y: i32, w: u32, h: u32) -> Result<Image> {
        let mut img = Image::new(w, h);
        let stride = img.stride();
        self.read_back(gpu, (x, y, w, h))?.wait()?.copy_to(&mut img.data, stride, image::copy_opaque);
        Ok(img)
    }
}

pub fn intersect(a: RECT, b: RECT) -> Option<RECT> {
    let r = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

pub fn union(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// What to keep of content that is brighter than SDR.
#[derive(Clone, Copy, PartialEq)]
pub enum Keep {
    Nothing,
    /// Only what `hdr::save` needs, converted on the graphics card.
    File,
    /// The original colours, for pictures that may change before they are saved.
    Colours,
}

/// Cuts a virtual desktop rectangle out of the frozen frames.
pub fn cut(gpu: &Gpu, frames: &[Frame], rect: RECT, keep: Keep) -> Result<Image> {
    let get = |keep| Cut::start(gpu, frames, Order { rect, keep, direct: false })?.image(gpu, frames);
    get(keep).or_else(|e| {
        if keep != Keep::File {
            return Err(e);
        }
        crate::log!("converting HDR content on the CPU: {e}");
        get(Keep::Colours)
    })
}

/// A rectangle of the frozen frames on its way to main memory. Started while the user still
/// selects, it is there when the mouse button is released.
pub struct Cut {
    pub order: Order,
    /// The rectangle without what is outside of all monitors.
    rect: RECT,
    parts: Vec<Part>,
    /// SDR white of the first monitor with HDR content. The picture has only one, so that of the
    /// others is brought to it.
    white: Option<f32>,
}

#[derive(Clone, Copy, PartialEq)]
pub struct Order {
    /// On the virtual desktop.
    pub rect: RECT,
    pub keep: Keep,
    /// The picture only gets copied and saved, see `Cut::shot`.
    pub direct: bool,
}

/// What a monitor contributes.
struct Part {
    frame: usize,
    region: Region,
    /// Position in the picture.
    at: (u32, u32),
    sdr: Readback,
    /// Tells whether there may be HDR content. `None` once that is known.
    peak: Option<Readback>,
    light: Option<Light>,
}

/// HDR content, for `Keep::File` and `Keep::Colours`.
enum Light {
    Samples(Samples),
    Floats(Readback),
}

impl Cut {
    /// Doesn't wait for the graphics card.
    pub fn start(gpu: &Gpu, frames: &[Frame], order: Order) -> Result<Cut> {
        let bounds = frames.iter().map(|f| f.monitor.rect).reduce(union).unwrap_or_default();
        let rect = intersect(order.rect, bounds).ok_or_else(Error::empty)?;
        let mut parts = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            let m = f.monitor.rect;
            let Some(r) = intersect(rect, m) else { continue };
            // Duplicated screens show the same.
            if frames[..i].iter().any(|f| f.monitor.rect == m) {
                continue;
            }
            let region = (r.left - m.left, r.top - m.top, (r.right - r.left) as u32, (r.bottom - r.top) as u32);
            let sdr = f.read_back(gpu, region)?;
            let peak = if order.keep != Keep::Nothing && f.float { Some(gpu.read_peak()?) } else { None };
            let at = ((r.left - rect.left) as u32, (r.top - rect.top) as u32);
            parts.push(Part { frame: i, region, at, sdr, peak, light: None });
        }
        unsafe { gpu.ctx.Flush() };
        Ok(Cut { order, rect, parts, white: None })
    }

    /// Starts what depends on the first results. Returns false if they aren't there yet, which
    /// doesn't happen with `wait`.
    pub fn go_on(&mut self, gpu: &Gpu, frames: &[Frame], wait: bool) -> Result<bool> {
        for p in &mut self.parts {
            if !wait && p.peak.as_mut().is_some_and(|peak| !peak.is_done()) {
                return Ok(false);
            }
            let Some(peak) = p.peak.take() else { continue };
            if !peak.wait()?.exceeds_sdr() {
                continue;
            }
            let f = &frames[p.frame];
            let white = *self.white.get_or_insert(f.monitor.white);
            // Without a graphics card the shader takes ten times as long as `hdr::to_png`.
            p.light = Some(if self.order.keep == Keep::File && !gpu.software {
                Light::Samples(gpu.samples(f.source(p.region), white / f.monitor.white)?)
            } else {
                let (x, y, w, h) = p.region;
                Light::Floats(gpu.read_back(&f.tex, DXGI_FORMAT_R16G16B16A16_FLOAT, (x as u32, y as u32, w, h))?)
            });
            unsafe { gpu.ctx.Flush() };
        }
        Ok(true)
    }

    /// Goes on as far as possible. Returns whether `shot` doesn't have to wait.
    pub fn is_ready(&mut self, gpu: &Gpu, frames: &[Frame]) -> Result<bool> {
        Ok(self.go_on(gpu, frames, false)? && self.parts.iter_mut().all(|p| p.sdr.is_done()))
    }

    /// The picture for copying and saving, without another copy of its pixels. Fails if there are
    /// no samples of the HDR content.
    pub fn shot(mut self, gpu: &Gpu, frames: &[Frame]) -> Result<Shot> {
        self.go_on(gpu, frames, true)?;
        let size = ((self.rect.right - self.rect.left) as u32, (self.rect.bottom - self.rect.top) as u32);
        let (mut parts, mut samples) = (Vec::new(), Vec::new());
        for p in self.parts {
            parts.push((p.at, p.sdr.wait()?));
            match p.light {
                Some(Light::Samples(s)) => samples.push((p.at.0, p.at.1, Arc::new(s))),
                Some(Light::Floats(_)) => return Err(Error::from(DXGI_ERROR_UNSUPPORTED)),
                None => {}
            }
        }
        let covered: u64 = parts.iter().map(|(_, p)| p.size.0 as u64 * p.size.1 as u64).sum();
        let opaque = covered == size.0 as u64 * size.1 as u64;
        let hdr = self.white.map(|white| Hdr { white, data: Vec::new(), parts: samples });
        Ok(Shot { size, opaque, parts, hdr })
    }

    /// The picture for everything else.
    pub fn image(mut self, gpu: &Gpu, frames: &[Frame]) -> Result<Image> {
        self.go_on(gpu, frames, true)?;
        let mut out = Image::new((self.rect.right - self.rect.left) as u32, (self.rect.bottom - self.rect.top) as u32);
        let (stride, len) = (out.stride(), out.data.len());
        let (common, count) = (self.white.unwrap_or(1.0), self.parts.len());
        let (mut data, mut dark, mut samples) = (Vec::new(), Vec::new(), Vec::new());
        for p in self.parts {
            let first = p.at.1 as usize * stride + p.at.0 as usize * 4;
            p.sdr.wait()?.copy_to(&mut out.data[first..], stride, image::copy_opaque);
            let found = AtomicBool::new(false);
            match p.light {
                Some(Light::Samples(s)) => samples.push((p.at.0, p.at.1, Arc::new(s))),
                Some(Light::Floats(light)) => {
                    if data.is_empty() {
                        data = vec![0; len];
                    }
                    let white = frames[p.frame].monitor.white;
                    let factor = common / white;
                    light.wait()?.copy_to(&mut data[first..], stride, |to: &mut [u16], from| {
                        to.copy_from_slice(from);
                        if !found.load(Relaxed) && hdr::has_content(from, white) {
                            found.store(true, Relaxed);
                        }
                        if factor != 1.0 {
                            to.iter_mut().for_each(|v| *v = hdr::to_half(hdr::from_half(*v) * factor));
                        }
                    });
                }
                None => {}
            }
            if !found.into_inner() {
                dark.push((first, (p.region.2, p.region.3)));
            }
        }
        if dark.len() < count {
            for (first, size) in dark {
                hdr::fill_from_sdr(&mut data[first..], stride, &out.data[first..], stride, size, common);
            }
            out.hdr = Some(Arc::new(Hdr::new(common, data)));
        } else if !samples.is_empty() {
            out.hdr = Some(Arc::new(Hdr { white: common, data, parts: samples }));
        }
        Ok(out)
    }
}

/// A picture that is still spread over the memory that the graphics cards wrote it to.
pub struct Shot {
    size: (u32, u32),
    opaque: bool,
    /// By their top left corner.
    parts: Vec<((u32, u32), Pixels)>,
    hdr: Option<Hdr>,
}

impl Picture for Shot {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn is_opaque(&self) -> bool {
        self.opaque
    }

    fn row(&self, y: usize) -> Cow<'_, [u8]> {
        let mut parts = self.parts.iter().filter_map(|((x, top), p)| {
            Some((*x as usize * 4, p.row::<u8>(y.checked_sub(*top as usize).filter(|y| *y < p.size.1 as usize)?)))
        });
        let len = self.size.0 as usize * 4;
        let first = parts.next();
        if let Some((_, row)) = first
            && row.len() == len
            && self.opaque
        {
            return row.into();
        }
        let mut out = vec![0; len];
        for (x, row) in first.into_iter().chain(parts) {
            image::copy_opaque(&mut out[x..][..row.len()], row);
        }
        out.into()
    }

    fn hdr(&self) -> Option<&Hdr> {
        self.hdr.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr::to_half;

    /// A monitor at (x, y) that shows a pattern, with highlights if `bright` is above 1.
    fn screen(gpu: &Gpu, (x, y): (i32, i32), (w, h): (u32, u32), hdr: Option<(f32, f32)>) -> Option<Frame> {
        let mut monitor = monitors().ok()?.remove(0);
        monitor.rect = RECT { left: x, top: y, right: x + w as i32, bottom: y + h as i32 };
        monitor.hdr = hdr.is_some();
        monitor.white = hdr.map_or(1.0, |h| h.0);
        let format = if hdr.is_some() { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        let tex = crate::layers::picture_texture(gpu, w, h, format).unwrap();
        let at = |i: u32, c: u32| (i % w * (c + 3) + i / w * 7 + i / 97 * c) % 256;
        let bytes: Vec<u8> = match hdr {
            // The fourth value of SDR screens means nothing.
            None => (0..w * h).flat_map(|i| [at(i, 0) as u8, at(i, 1) as u8, at(i, 2) as u8, i as u8]).collect(),
            Some((white, bright)) => (0..w * h)
                .flat_map(|i| [0, 1, 2, 3].map(|c| to_half(at(i, c) as f32 / 255.0 * white * bright)))
                .flat_map(u16::to_le_bytes)
                .collect(),
        };
        let row = w * if hdr.is_some() { 8 } else { 4 };
        unsafe { gpu.ctx.UpdateSubresource(&tex, 0, None, bytes.as_ptr().cast(), row, 0) };
        let view = srv(&gpu.d3d, &tex).unwrap();
        Some(Frame { monitor, tex, view, float: hdr.is_some() })
    }

    fn decoded(png: &[u8]) -> (png::ColorType, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut out).unwrap();
        (reader.info().color_type, out)
    }

    /// The direct way must save the same as the one through an `Image`.
    #[test]
    fn shots_are_like_images() {
        let gpu = Gpu::new().unwrap();
        let (sdr, white, other, plain) = (None, Some((2.5, 3.0)), Some((3.75, 2.0)), Some((2.5, 1.0)));
        for (name, screens, rect) in [
            ("one", vec![((0, 0), (301, 203), sdr)], (0, 0, 301, 203)),
            ("part", vec![((0, 0), (301, 203), sdr)], (17, 5, 50, 6)),
            ("pixel", vec![((-301, 0), (301, 203), white)], (-1, 202, 9, 300)),
            ("hdr", vec![((0, 0), (301, 203), white)], (3, 1, 300, 203)),
            ("hdr without content", vec![((0, 0), (301, 203), plain)], (3, 1, 300, 203)),
            ("two", vec![((0, 0), (300, 200), sdr), ((300, 0), (260, 200), sdr)], (10, 10, 555, 190)),
            ("mixed", vec![((0, 0), (300, 200), sdr), ((300, 0), (260, 200), white)], (0, 0, 560, 200)),
            ("whites", vec![((0, 0), (300, 200), white), ((300, 0), (260, 200), other)], (0, 0, 560, 200)),
            ("one bright", vec![((0, 0), (300, 200), plain), ((300, 0), (260, 200), other)], (0, 0, 560, 200)),
            ("gaps", vec![((0, 0), (300, 200), sdr), ((300, 60), (260, 300), white)], (-50, 0, 700, 360)),
            ("duplicated", vec![((0, 0), (300, 200), sdr), ((0, 0), (300, 200), sdr)], (0, 0, 300, 200)),
        ] {
            let frames: Option<Vec<_>> = screens.into_iter().map(|(at, size, hdr)| screen(&gpu, at, size, hdr)).collect();
            // A PC without a monitor.
            let Some(frames) = frames else { return };
            let rect = RECT { left: rect.0, top: rect.1, right: rect.2, bottom: rect.3 };
            let img = cut(&gpu, &frames, rect, Keep::Colours).unwrap();
            let shot = Cut::start(&gpu, &frames, Order { rect, keep: Keep::File, direct: true }).unwrap().shot(&gpu, &frames).unwrap();
            assert_eq!((shot.size(), shot.is_opaque()), (img.size(), img.is_opaque()), "{name}");
            assert_eq!(decoded(&image::to_png(&shot)), decoded(&image::to_png(&img)), "{name}");
            // The same samples in a picture of one piece, for the border and free-form selections.
            let file = cut(&gpu, &frames, rect, Keep::File).unwrap();
            assert!(file.data == img.data, "{name}");
            let second = |hdr: Option<&Hdr>, img: &dyn Picture| hdr.filter(|h| h.needed()).map(|h| decoded(&hdr::to_png(img, h)));
            let (a, b) = (second(shot.hdr(), &shot), second(img.hdr(), &img));
            assert!(a == b, "HDR of {name}");
            assert!(a == second(file.hdr(), &file), "HDR samples of {name}");
            if name != "pixel" {
                assert_eq!(a.is_some(), ["hdr", "mixed", "whites", "one bright", "gaps"].contains(&name), "{name}");
            }
        }
    }
}
