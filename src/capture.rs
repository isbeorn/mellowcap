//! Monitor enumeration and still capture of the desktop at native precision.

use crate::gpu::{Gpu, Source, srv};
use crate::hdr::{self, Hdr};
use crate::image::{Image, blit};
use std::sync::Arc;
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
#[cfg(test)]
pub fn grab(gpu: &Gpu, monitor: &Monitor) -> Result<Frame> {
    finish_grab(gpu, monitor, duplicate(gpu, monitor))
}

/// Starts desktop duplication, the fastest way to read the screen. The first frame arrives
/// with the next composition of that monitor.
fn duplicate(gpu: &Gpu, monitor: &Monitor) -> Result<IDXGIOutputDuplication> {
    let same_gpu = monitor.adapter_luid.LowPart == gpu.adapter_luid.LowPart
        && monitor.adapter_luid.HighPart == gpu.adapter_luid.HighPart;
    if !same_gpu || monitor.rotated {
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

fn copy_frame(gpu: &Gpu, monitor: &Monitor, desktop: &ID3D11Texture2D) -> Result<Frame> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        desktop.GetDesc(&mut desc);
        let tex = gpu.texture(
            desc.Width,
            desc.Height,
            desc.Format,
            D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
        )?;
        gpu.ctx.CopyResource(&tex, desktop);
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
pub fn start_all(gpu: &Gpu) -> Result<Pending> {
    // All monitors start before the first one is read, so that their waits overlap.
    Ok(Pending(monitors()?.into_iter().map(|m| (m.clone(), duplicate(gpu, &m))).collect()))
}

impl Pending {
    pub fn monitors(&self) -> impl Iterator<Item = &Monitor> {
        self.0.iter().map(|(m, _)| m)
    }

    /// Waits for the pictures, in the order of `monitors`. Fails only if there are none at all.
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
    Ok(start_all(gpu)?.finish(gpu)?.into_iter().flatten().collect())
}

impl Frame {
    /// Converts a region (monitor-local pixels) to SDR and reads it back.
    pub fn read_sdr(&self, gpu: &Gpu, x: i32, y: i32, w: u32, h: u32) -> Result<Image> {
        if !self.float {
            let mut img = gpu.read_bgra(&self.tex, x as u32, y as u32, w, h)?;
            img.data.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
            return Ok(img);
        }
        gpu.to_sdr(Source { view: &self.view, x, y, w, h, white: Some(self.monitor.white) })
    }

    /// Reads the region that `read_sdr` just converted with its original brightness. `None` if
    /// SDR can hold all of it.
    fn read_hdr(&self, gpu: &Gpu, x: i32, y: i32, w: u32, h: u32) -> Result<Option<Arc<Hdr>>> {
        if !self.float || !gpu.exceeds_sdr()? {
            return Ok(None);
        }
        let white = self.monitor.white;
        let data = gpu.read(&self.tex, DXGI_FORMAT_R16G16B16A16_FLOAT, x as u32, y as u32, w, h)?;
        Ok(hdr::has_content(&data, white).then(|| Arc::new(Hdr { white, data })))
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

/// Cuts a virtual desktop rectangle out of the frozen frames. With `hdr`, HDR content is also
/// kept with its original brightness.
pub fn cut(gpu: &Gpu, frames: &[Frame], rect: RECT, hdr: bool) -> Result<Image> {
    let bounds = frames.iter().map(|f| f.monitor.rect).reduce(union).unwrap_or_default();
    let rect = intersect(rect, bounds).ok_or_else(Error::empty)?;
    let mut parts = Vec::new();
    for f in frames {
        if let Some(r) = intersect(rect, f.monitor.rect) {
            let m = f.monitor.rect;
            let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
            let (x, y) = (r.left - m.left, r.top - m.top);
            let mut img = f.read_sdr(gpu, x, y, w, h)?;
            if hdr {
                img.hdr = f.read_hdr(gpu, x, y, w, h)?;
            }
            parts.push((r, img));
        }
    }
    if parts.len() == 1 && parts[0].0 == rect {
        return Ok(parts.pop().unwrap().1);
    }
    let mut out = Image::new((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32);
    for (r, img) in &parts {
        out.blit(img, r.left - rect.left, r.top - rect.top);
    }
    if let Some(white) = parts.iter().find_map(|(_, img)| img.hdr.as_ref().map(|h| h.white)) {
        let mut data = vec![0; out.data.len()];
        for (r, img) in &parts {
            let converted;
            let part = match &img.hdr {
                Some(h) => &h.data,
                None => {
                    converted = hdr::from_sdr(img, white);
                    &converted
                }
            };
            blit(&mut data, out.size(), part, img.size(), r.left - rect.left, r.top - rect.top);
        }
        out.hdr = Some(Arc::new(Hdr { white, data }));
    }
    Ok(out)
}
