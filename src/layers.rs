//! What the selection overlay shows, as layers that the compositor puts together. The picture of
//! the screen is shown from where it was captured, and moving the selection draws nothing.

use crate::capture::Frame;
use crate::gpu::{Gpu, create_device};
use crate::ui::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread::JoinHandle;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::CompositionSwapchain::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::*;
use windows_numerics::Matrix3x2;

/// Opacity of the black over everything that isn't selected. Blending happens in linear light on
/// HDR monitors, which needs a stronger one. Only with half floats, though: Windows darkens much
/// more with the same opacity in 8 bits there.
fn dim(hdr: bool) -> f32 {
    if hdr { 1.0 - 0.55f32.powf(2.2) } else { 0.45 }
}

pub fn dim_color(hdr: bool) -> Color {
    rgb(0).alpha(dim(hdr))
}

/// The format of layers with see-through parts.
fn format(hdr: bool) -> DXGI_FORMAT {
    if hdr { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM }
}

/// Draws the parts that aren't plain rectangles. One for all windows.
pub struct Painter {
    dc: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    round: ID2D1StrokeStyle,
    formats: RefCell<HashMap<(u32, bool, bool), IDWriteTextFormat>>,
}

impl Painter {
    pub fn new(gpu: &Gpu) -> Result<Painter> {
        unsafe {
            let dc = gpu.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
            Ok(Painter { dc, brush, round: round_stroke(gpu)?, formats: Default::default() })
        }
    }

    /// Records what `draw` does and finds the pixels it touches.
    fn record(&self, gpu: &Gpu, scale: f32, white: Option<f32>, draw: impl FnOnce(&Canvas)) -> Result<(ID2D1CommandList, D2D_RECT_F)> {
        unsafe {
            let list = self.dc.CreateCommandList()?;
            self.dc.SetTarget(&list);
            self.dc.BeginDraw();
            let canvas = Canvas {
                gpu,
                dc: &self.dc,
                brush: &self.brush,
                round: &self.round,
                formats: &self.formats,
                white,
                scale,
                origin: (0.0, 0.0),
            };
            canvas.dip();
            draw(&canvas);
            canvas.pixels(0.0, 0.0);
            let result = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            result?;
            list.Close()?;
            let bounds = self.dc.GetImageWorldBounds(&list)?;
            Ok((list, bounds))
        }
    }
}

/// A part of the overlay that is drawn. Its surface is only as large as what is on it.
struct Drawn {
    /// scRGB value of SDR white on HDR monitors.
    white: Option<f32>,
    visual: IDCompositionVisual,
    surface: RefCell<Option<(IDCompositionSurface, u32, u32)>>,
    shown: Cell<bool>,
}

impl Drawn {
    fn hide(&self) -> Result<()> {
        if self.shown.replace(false) {
            unsafe { self.visual.SetContent(None)? };
        }
        Ok(())
    }

    fn draw(&self, gpu: &Gpu, painter: &Painter, scale: f32, limit: (u32, u32), draw: impl FnOnce(&Canvas)) -> Result<()> {
        let (list, b) = painter.record(gpu, scale, self.white, draw)?;
        let (left, top) = (b.left.floor().max(0.0), b.top.floor().max(0.0));
        let (right, bottom) = (b.right.ceil().min(limit.0 as f32), b.bottom.ceil().min(limit.1 as f32));
        // Also covers an empty recording.
        if !(right > left && bottom > top) {
            return self.hide();
        }
        let (w, h) = ((right - left) as u32, (bottom - top) as u32);
        let mut kept = self.surface.borrow_mut();
        // It stays while it fits, because the size often changes by a few pixels.
        let fits = |(_, sw, sh): &(_, u32, u32)| *sw >= w && *sh >= h && (sw * sh) as u64 <= 4 * (w as u64 * h as u64) + 65536;
        let new = !kept.as_ref().is_some_and(fits);
        unsafe {
            if new {
                let (w, h) = (w.next_multiple_of(64), h.next_multiple_of(64));
                let surface = gpu.dcomp.CreateSurface(w, h, format(self.white.is_some()), DXGI_ALPHA_MODE_PREMULTIPLIED)?;
                *kept = Some((surface, w, h));
            }
            let (surface, w, h) = kept.as_ref().unwrap();
            let mut at = POINT::default();
            let back: IDXGISurface = surface.BeginDraw(None, &mut at)?;
            let result = (|| {
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: format(self.white.is_some()),
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                };
                let (dc, x, y) = (&painter.dc, at.x as f32, at.y as f32);
                let target = dc.CreateBitmapFromDxgiSurface(&back, Some(&props))?;
                dc.SetTarget(&target);
                dc.BeginDraw();
                dc.SetTransform(&Matrix3x2::identity());
                // The surface may be a part of a larger texture.
                dc.PushAxisAlignedClip(&rect(x, y, *w as f32, *h as f32).d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
                dc.Clear(None);
                dc.DrawImage(
                    &list,
                    Some(&vec2(x - left, y - top)),
                    None,
                    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    D2D1_COMPOSITE_MODE_SOURCE_OVER,
                );
                dc.PopAxisAlignedClip();
                let result = dc.EndDraw(None, None);
                dc.SetTarget(None);
                result
            })();
            surface.EndDraw()?;
            result?;
            self.visual.SetOffsetX2(left)?;
            self.visual.SetOffsetY2(top)?;
            if !self.shown.replace(true) || new {
                self.visual.SetContent(surface)?;
            }
        }
        Ok(())
    }
}

/// A single colour, stretched to a rectangle.
struct Fill(IDCompositionVisual, Cell<RECT>);

impl Fill {
    fn place(&self, r: RECT) -> Result<()> {
        let empty = r.right <= r.left || r.bottom <= r.top;
        // Far outside of every window.
        let r = if empty { RECT { left: -65536, top: -65536, right: -65535, bottom: -65535 } } else { r };
        if self.1.replace(r) != r {
            let m = Matrix3x2 {
                M11: (r.right - r.left) as f32,
                M12: 0.0,
                M21: 0.0,
                M22: (r.bottom - r.top) as f32,
                M31: r.left as f32,
                M32: r.top as f32,
            };
            unsafe { self.0.SetTransform2(&m)? };
        }
        Ok(())
    }
}

/// One pixel of a colour with premultiplied alpha.
fn pixel<T>(gpu: &Gpu, format: DXGI_FORMAT, bgra: [T; 4]) -> Result<IDCompositionSurface> {
    unsafe {
        let s = gpu.dcomp.CreateSurface(1, 1, format, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
        let mut at = POINT::default();
        let tex: ID3D11Texture2D = s.BeginDraw(None, &mut at)?;
        let (x, y) = (at.x as u32, at.y as u32);
        let area = D3D11_BOX { left: x, top: y, front: 0, right: x + 1, bottom: y + 1, back: 1 };
        gpu.ctx.UpdateSubresource(&tex, 0, Some(&area), bgra.as_ptr().cast(), size_of_val(&bgra) as u32, 0);
        s.EndDraw()?;
        Ok(s)
    }
}

/// The colours of the plain rectangles, shared by the windows.
pub struct Colors {
    dim: [IDCompositionSurface; 2],
    white: IDCompositionSurface,
    /// Not fully transparent, so the window receives the mouse there.
    catch: IDCompositionSurface,
}

impl Colors {
    pub fn new(gpu: &Gpu) -> Result<Colors> {
        let small = format(false);
        Ok(Colors {
            dim: [
                pixel(gpu, small, [0, 0, 0, (dim(false) * 255.0).round() as u8])?,
                pixel(gpu, format(true), [0, 0, 0, crate::hdr::to_half(dim(true))])?,
            ],
            white: pixel(gpu, small, [255u8; 4])?,
            catch: pixel(gpu, small, [0u8, 0, 0, 1])?,
        })
    }
}

/// What the plain layers show, in pixels of the window.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Scene {
    /// Show the frozen picture rather than the live desktop.
    pub frozen: bool,
    /// Darken everything outside of `hole`.
    pub dim: bool,
    pub hole: Option<RECT>,
    /// Width of the white frame around the hole, 0 for none.
    pub frame: i32,
}

/// The four rectangles of `outer` around `inner`, which may be anywhere.
fn around(outer: RECT, inner: RECT) -> [RECT; 4] {
    let (l, r) = (inner.left.clamp(outer.left, outer.right), inner.right.clamp(outer.left, outer.right));
    let (t, b) = (inner.top.clamp(outer.top, outer.bottom), inner.bottom.clamp(outer.top, outer.bottom));
    if l >= r || t >= b {
        return [outer, RECT::default(), RECT::default(), RECT::default()];
    }
    [
        RECT { bottom: t, ..outer },
        RECT { top: b, ..outer },
        RECT { top: t, bottom: b, right: l, ..outer },
        RECT { top: t, bottom: b, left: r, ..outer },
    ]
}

pub struct Layers {
    _target: IDCompositionTarget,
    size: (u32, u32),
    scale: f32,
    picture: IDCompositionVisual,
    has_picture: Cell<bool>,
    dim: [Fill; 4],
    frame: [Fill; 4],
    catch: Fill,
    detail: Drawn,
    bar: Drawn,
}

impl Layers {
    pub fn new(gpu: &Gpu, colors: &Colors, hwnd: HWND, size: (u32, u32), scale: f32, white: Option<f32>) -> Result<Layers> {
        unsafe {
            let target = gpu.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let root = gpu.dcomp.CreateVisual()?;
            let last: RefCell<Option<IDCompositionVisual>> = RefCell::new(None);
            // From bottom to top.
            let add = || -> Result<IDCompositionVisual> {
                let v = gpu.dcomp.CreateVisual()?;
                let below = last.replace(Some(v.clone()));
                root.AddVisual(&v, true, below.as_ref())?;
                Ok(v)
            };
            let fill = |content: &IDCompositionSurface| -> Result<Fill> {
                let v = add()?;
                v.SetContent(content)?;
                v.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR)?;
                v.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)?;
                let f = Fill(v, Cell::new(RECT { right: 1, bottom: 1, ..Default::default() }));
                f.place(RECT::default())?;
                Ok(f)
            };
            let four = |c| -> Result<[Fill; 4]> { Ok([fill(c)?, fill(c)?, fill(c)?, fill(c)?]) };
            let drawn = || -> Result<Drawn> {
                Ok(Drawn {
                    white,
                    visual: add()?,
                    surface: Default::default(),
                    shown: Cell::new(false),
                })
            };
            let picture = add()?;
            let catch = fill(&colors.catch)?;
            let dim = four(&colors.dim[white.is_some() as usize])?;
            let frame = four(&colors.white)?;
            let (detail, bar) = (drawn()?, drawn()?);
            target.SetRoot(&root)?;
            Ok(Layers {
                _target: target,
                size,
                scale,
                picture,
                has_picture: Cell::new(false),
                dim,
                frame,
                catch,
                detail,
                bar,
            })
        }
    }

    pub fn arrange(&self, scene: Scene) -> Result<()> {
        let full = RECT { left: 0, top: 0, right: self.size.0 as i32, bottom: self.size.1 as i32 };
        let nothing = RECT::default();
        // Moved aside instead of removed, so its content stays attached.
        let frozen = scene.frozen && self.has_picture.get();
        unsafe { self.picture.SetOffsetX2(if frozen { 0.0 } else { -65536.0 })? };
        self.catch.place(if frozen { nothing } else { full })?;
        let hole = scene.hole.unwrap_or(nothing);
        let dark = if scene.dim { around(full, hole) } else { [nothing; 4] };
        let w = scene.frame;
        let line = if scene.hole.is_some() && w > 0 {
            around(RECT { left: hole.left - w, top: hole.top - w, right: hole.right + w, bottom: hole.bottom + w }, hole)
        } else {
            [nothing; 4]
        };
        for (f, r) in self.dim.iter().zip(dark).chain(self.frame.iter().zip(line)) {
            f.place(r)?;
        }
        Ok(())
    }

    /// Draws what belongs to the selection: size, handles, marks, magnifier.
    pub fn detail(&self, gpu: &Gpu, painter: &Painter, draw: impl FnOnce(&Canvas)) -> Result<()> {
        self.detail.draw(gpu, painter, self.scale, self.size, draw)
    }

    /// Draws the toolbar with its menus.
    pub fn bar(&self, gpu: &Gpu, painter: &Painter, draw: impl FnOnce(&Canvas)) -> Result<()> {
        self.bar.draw(gpu, painter, self.scale, self.size, draw)
    }

    pub fn hide_bar(&self) -> Result<()> {
        self.bar.hide()
    }
}

/// Keeps the frozen pictures on screen. Holds no pixels of its own unless they had to be copied.
#[derive(Default)]
pub struct Pictures(#[allow(dead_code)] Option<Shared>);

/// Puts the pictures into the layers. The caller commits.
pub fn show_pictures(gpu: &Gpu, pictures: &[(&Layers, &Frame)]) -> Result<Pictures> {
    let frames: Vec<_> = pictures.iter().map(|(_, f)| (&f.tex, f.float)).collect();
    // Another graphics card can't be relied on to show textures of this one.
    let near = pictures.iter().all(|(_, f)| f.monitor.is_on(gpu));
    let shared = near.then(|| Shared::new(gpu, &frames).ok()).flatten();
    for (i, (layers, frame)) in pictures.iter().enumerate() {
        unsafe {
            match &shared {
                Some(s) => layers.picture.SetContent(&s.contents[i])?,
                None => layers.picture.SetContent(&copied(gpu, frame)?)?,
            }
        }
        layers.has_picture.set(true);
    }
    Ok(Pictures(shared))
}

/// Lets the compositor read the textures of the frames directly.
pub struct Shared {
    manager: IPresentationManager,
    _surfaces: Vec<IPresentationSurface>,
    contents: Vec<IUnknown>,
    device: usize,
}

/// The device on which this works. Where Windows refuses it, the first try can take seconds and
/// the next one may never return.
static WORKS: AtomicUsize = AtomicUsize::new(0);

/// Tries once per device whether the compositor can show our textures, on another thread and with
/// a graphics device of its own, so that nothing ever waits for it. Until then, pictures are
/// copied. Returns the thread if this is the first call.
pub fn check_sharing(gpu: &Gpu) -> Option<JoinHandle<()>> {
    static CHECKED: AtomicUsize = AtomicUsize::new(0);
    let device = gpu.d3d.as_raw() as usize;
    if CHECKED.swap(device, Relaxed) == device {
        return None;
    }
    let adapter = unsafe { gpu.d3d.cast::<IDXGIDevice>().and_then(|d| d.GetAdapter()) };
    let adapter = adapter.and_then(|a| a.cast::<IDXGIAdapter1>()).ok()?;
    Some(std::thread::spawn(move || {
        let works = || unsafe {
            let (d3d, _) = create_device(Some(&adapter), false)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
            let tex = shareable(&d3d, 16, 16, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            Shared::create(&d3d, &dcomp, &[(&tex, false)], 0).map(drop)
        };
        match works() {
            Ok(()) => WORKS.store(device, Relaxed),
            Err(e) => crate::log!("pictures need a copy: {e}"),
        }
    }))
}

impl Shared {
    /// `frames` are textures and whether they hold scRGB floats.
    pub fn new(gpu: &Gpu, frames: &[(&ID3D11Texture2D, bool)]) -> Result<Shared> {
        let device = gpu.d3d.as_raw() as usize;
        if WORKS.load(Relaxed) != device {
            return Err(DXGI_ERROR_UNSUPPORTED.into());
        }
        Self::create(&gpu.d3d, &gpu.dcomp, frames, device).inspect_err(|e| {
            crate::log!("pictures need a copy from now on: {e}");
            WORKS.store(0, Relaxed);
        })
    }

    fn create(
        d3d: &ID3D11Device,
        dcomp: &IDCompositionDevice,
        frames: &[(&ID3D11Texture2D, bool)],
        device: usize,
    ) -> Result<Shared> {
        unsafe {
            let manager = presentation_factory(d3d)?.CreatePresentationManager()?;
            let (mut surfaces, mut contents) = (Vec::new(), Vec::new());
            for (tex, float) in frames {
                const READ_WRITE: u32 = 3;
                let handle = Owned::new(DCompositionCreateSurfaceHandle(READ_WRITE, None)?);
                let surface = manager.CreatePresentationSurface(*handle)?;
                surface.SetBuffer(&manager.AddBufferFromResource(*tex)?)?;
                surface.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE)?;
                surface.SetColorSpace(if *float {
                    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                } else {
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                })?;
                contents.push(dcomp.CreateSurfaceFromHandle(*handle)?);
                surfaces.push(surface);
            }
            manager.Present()?;
            Ok(Shared { manager, _surfaces: surfaces, contents, device })
        }
    }

    pub fn is_lost(&self) -> bool {
        unsafe { self.manager.GetLostEvent().is_ok_and(|e| WaitForSingleObject(*Owned::new(e), 0) == WAIT_OBJECT_0) }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.is_lost() {
            let _ = WORKS.compare_exchange(self.device, 0, Relaxed, Relaxed);
        }
    }
}

/// Missing in Windows 10, where the program would not even start if it was linked normally.
fn presentation_factory(d3d: &ID3D11Device) -> Result<IPresentationFactory> {
    type Create = unsafe extern "system" fn(*mut std::ffi::c_void, *const GUID, *mut *mut std::ffi::c_void) -> HRESULT;
    unsafe {
        let f = GetProcAddress(GetModuleHandleW(w!("dcomp.dll"))?, s!("CreatePresentationFactory")).ok_or_else(Error::from_thread)?;
        let create: Create = std::mem::transmute(f);
        let mut out = std::ptr::null_mut();
        create(d3d.as_raw(), &IPresentationFactory::IID, &mut out).ok()?;
        let factory = IPresentationFactory::from_raw(out);
        if factory.IsPresentationSupported() != 0 { Ok(factory) } else { Err(DXGI_ERROR_UNSUPPORTED.into()) }
    }
}

fn copied(gpu: &Gpu, frame: &Frame) -> Result<IDCompositionSurface> {
    let format = if frame.float { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
    unsafe {
        let surface = gpu.dcomp.CreateSurface(frame.monitor.width(), frame.monitor.height(), format, DXGI_ALPHA_MODE_IGNORE)?;
        let mut at = POINT::default();
        let tex: ID3D11Texture2D = surface.BeginDraw(None, &mut at)?;
        gpu.ctx.CopySubresourceRegion(&tex, 0, at.x as u32, at.y as u32, 0, &frame.tex, 0, None);
        surface.EndDraw()?;
        Ok(surface)
    }
}

/// A texture that `show_pictures` can show without a copy.
pub fn picture_texture(gpu: &Gpu, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    shareable(&gpu.d3d, w, h, format)
}

fn shareable(d3d: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut tex))? };
    Ok(tex.unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pixel outside of the hole is covered exactly once, and none inside.
    #[test]
    fn around_covers_each_pixel_once() {
        let outer = RECT { left: 0, top: 0, right: 9, bottom: 7 };
        for l in -3..12 {
            for t in -3..10 {
                for (w, h) in [(0, 0), (1, 1), (4, 3), (20, 2), (3, 20), (30, 30)] {
                    let hole = RECT { left: l, top: t, right: l + w, bottom: t + h };
                    let parts = around(outer, hole);
                    for y in 0..7 {
                        for x in 0..9 {
                            let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
                            let n = parts.iter().filter(|r| inside(r)).count();
                            assert_eq!(n, !inside(&hole) as usize, "{x},{y} around {hole:?}");
                        }
                    }
                }
            }
        }
    }
}
