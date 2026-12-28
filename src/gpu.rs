//! Shared D3D11 / Direct2D / DirectComposition devices and the HDR to SDR converter.

use crate::hdr;
use crate::image::{Image, rows};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::SystemServices::*;
use windows::core::*;

macro_rules! shader {
    ($d3d:expr, $create:ident, $name:literal) => {{
        let mut out = None;
        $d3d.$create(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso")), None, Some(&mut out))?;
        out.unwrap()
    }};
}

/// More than the devices need on their own, but less than the picture of a monitor.
const IDLE_VIDEO_MEMORY: u64 = 32 << 20;

pub struct Gpu {
    pub d3d: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub adapter_luid: LUID,
    /// There is no usable graphics card, the CPU does its work.
    pub software: bool,
    pub d2d_factory: ID2D1Factory1,
    pub d2d: ID2D1Device,
    pub dwrite: IDWriteFactory,
    pub dcomp: IDCompositionDevice,
    pub tonemapper: ToneMapper,
    pub sampler: Arc<OnceLock<Result<Sampler>>>,
}

/// Bytes that `Gpu::samples` converts at a time.
const STRIP: u32 = 4 << 20;

/// The shader of `Gpu::samples` and its table.
type Sampler = (ID3D11ComputeShader, ID3D11ShaderResourceView);

/// Creates a D3D11 device on `adapter`, or on the default adapter with a WARP fallback.
pub fn create_device(adapter: Option<&IDXGIAdapter1>, video: bool) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT
        | if video {
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT
        } else {
            // Showing our own textures without a copy depends on it, see `layers::show_pictures`.
            D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS
        };
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let try_create = |adapter: Option<&IDXGIAdapter1>, kind| unsafe {
        let adapter = adapter.map(|a| a.cast::<IDXGIAdapter>()).transpose()?;
        let (mut device, mut ctx) = (None, None);
        D3D11CreateDevice(
            adapter.as_ref(),
            kind,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        Ok((device.unwrap(), ctx.unwrap()))
    };
    let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
    try_create(adapter, kind).or_else(|_: Error| try_create(None, D3D_DRIVER_TYPE_WARP))
}

impl Gpu {
    pub fn new() -> Result<Self> {
        unsafe {
            let dxgi: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let adapter = primary_adapter(&dxgi);
            let (d3d, ctx) = create_device(adapter.as_ref(), false)?;
            let dxgi_device: IDXGIDevice = d3d.cast()?;
            let adapter = dxgi_device.GetAdapter()?;
            let adapter_luid = adapter.GetDesc()?.AdapterLuid;
            let flags = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?.Flags;
            let software = flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = d2d_factory.CreateDevice(&dxgi_device)?;
            let dwrite = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let dcomp = DCompositionCreateDevice(&dxgi_device)?;
            let tonemapper = ToneMapper::new(&d3d)?;
            // `Samples` get read and freed on other threads.
            if let Ok(threads) = ctx.cast::<ID3D11Multithread>() {
                let _ = threads.SetMultithreadProtected(true);
            }
            let sampler = Default::default();
            Ok(Self { d3d, ctx, adapter_luid, software, d2d_factory, d2d, dwrite, dcomp, tonemapper, sampler })
        }
    }

    /// Gives memory back that drivers, Direct2D and DirectComposition keep for reuse.
    pub fn trim(gpu: &mut Rc<Gpu>) {
        crate::layers::check_sharing(gpu);
        gpu.tonemapper.grid.borrow_mut().take();
        gpu.release();
        // DirectComposition keeps the surfaces of closed windows. All of our windows hold a
        // reference, so there are none if this one is unique. A new device makes the next snip
        // slower, so it has to be worth it.
        if gpu.video_memory().is_none_or(|bytes| bytes > IDLE_VIDEO_MEMORY)
            && let Some(gpu) = Rc::get_mut(gpu)
            && let Ok(device) = gpu.d3d.cast::<IDXGIDevice>()
            && let Ok(new) = unsafe { DCompositionCreateDevice(&device) }
        {
            gpu.dcomp = new;
        }
        // The same for what the heap keeps after all the threads that compressed a picture.
        let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
        let (data, size) = ((&raw const info).cast(), size_of_val(&info));
        let _ = unsafe { HeapSetInformation(None, HeapOptimizeResources, Some(data), size) };
    }

    /// What this process uses on the graphics card.
    pub fn video_memory(&self) -> Option<u64> {
        unsafe {
            let adapter: IDXGIAdapter3 = self.d3d.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.cast().ok()?;
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).ok()?;
            Some(info.CurrentUsage)
        }
    }

    fn release(&self) {
        unsafe {
            self.d2d.ClearResources(0);
            self.ctx.ClearState();
            self.ctx.Flush();
            if let Ok(dxgi) = self.d3d.cast::<IDXGIDevice3>() {
                dxgi.Trim();
            }
        }
    }

    pub fn is_lost(&self) -> bool {
        unsafe { self.d3d.GetDeviceRemovedReason().is_err() }
    }

    pub fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> Result<ID3D11Texture2D> {
        texture(&self.d3d, w, h, format, bind)
    }

    /// Reads a BGRA8 region of a texture back to the CPU.
    pub fn read_bgra(&self, tex: &ID3D11Texture2D, x: u32, y: u32, w: u32, h: u32) -> Result<Image> {
        let data = self.read(tex, DXGI_FORMAT_B8G8R8A8_UNORM, x, y, w, h)?;
        Ok(Image { width: w, height: h, data, hdr: None })
    }

    /// Converts to SDR, into a new texture.
    pub fn to_sdr(&self, src: Source) -> Result<ID3D11Texture2D> {
        let size = (src.w, src.h);
        let out = self.texture(src.w, src.h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET)?;
        let mut rtv = None;
        unsafe { self.d3d.CreateRenderTargetView(&out, None, Some(&mut rtv))? };
        self.tonemapper.convert(&self.d3d, &self.ctx, src, Target::Rgb(&rtv.unwrap()), size, 1.0)?;
        Ok(out)
    }

    /// Starts to read the brightest pixel of the picture that `to_sdr` converted last, see
    /// `exceeds_sdr`.
    pub fn read_peak(&self) -> Result<Readback> {
        let view = self.tonemapper.grid.borrow().as_ref().map(|g| g.global.0.clone()).ok_or_else(Error::empty)?;
        let tex = unsafe { view.GetResource()? }.cast()?;
        self.read_back(&tex, DXGI_FORMAT_R32_UINT, (0, 0, 2, 1))
    }

    /// Reads a region of a texture whose format has four values of type `T` per pixel.
    pub fn read<T: Copy + Default + Send + Sync>(
        &self,
        tex: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<T>> {
        let row = w as usize * 4;
        let mut data = vec![T::default(); row * h as usize];
        self.read_back(tex, format, (x, y, w, h))?.wait()?.copy_to(&mut data, row, |to, from| to.copy_from_slice(from));
        Ok(data)
    }

    /// Starts to copy a region (x, y, width, height) of a texture to main memory. The copy begins
    /// with the next `Flush` or `Readback::wait`.
    pub fn read_back(&self, tex: &ID3D11Texture2D, format: DXGI_FORMAT, (x, y, w, h): (u32, u32, u32, u32)) -> Result<Readback> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        let region = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
        unsafe {
            self.d3d.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = Staging { tex: staging, ctx: self.ctx.clone(), mapped: false };
            self.ctx.CopySubresourceRegion(staging.tex(), 0, 0, 0, 0, tex, 0, Some(&region));
            Ok(Readback { size: (w, h), staging })
        }
    }

    /// Makes the first call of `samples` faster. The driver takes up to 50 ms for a new shader.
    pub fn prepare_samples(&self) {
        if self.sampler.get().is_none() {
            let (d3d, out) = (self.d3d.clone(), self.sampler.clone());
            std::thread::spawn(move || {
                out.get_or_init(|| sampler(&d3d));
            });
        }
    }

    /// Starts to convert a region of an scRGB texture to the samples of the HDR file. `factor`
    /// brings its brightness to that of the whole picture.
    pub fn samples(&self, src: Source, factor: f32) -> Result<Samples> {
        let (size, white) = ((src.w, src.h), src.white.unwrap_or(1.0));
        let row = src.w.div_ceil(8) * 36;
        // The graphics card needs memory for one strip only.
        let rows = (STRIP / row).max(1).next_multiple_of(16).min(src.h);
        let (strips, bytes) = (src.h.div_ceil(rows), rows * row);
        // After the samples, one word per strip tells whether it has content for HDR.
        let all = row.checked_mul(src.h).and_then(|n| n.checked_add(strips * 4)).ok_or_else(Error::empty)?;
        let (shader, table) = self.sampler.get_or_init(|| sampler(&self.d3d)).as_ref().map_err(Error::clone)?;
        let limits = hdr::limits(white).map(|h| hdr::from_half(h).to_bits());
        unsafe {
            let raw = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
            let result = self.buffer(bytes + 4, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS, raw)?;
            let staging = self.buffer(all, D3D11_USAGE_STAGING, D3D11_BIND_FLAG(0), D3D11_RESOURCE_MISC_FLAG(0))?;
            let constants = self.buffer(32, D3D11_USAGE_DEFAULT, D3D11_BIND_CONSTANT_BUFFER, D3D11_RESOURCE_MISC_FLAG(0))?;
            let desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: bytes / 4 + 1,
                        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                    },
                },
            };
            let mut view = None;
            self.d3d.CreateUnorderedAccessView(&result, Some(&desc), Some(&mut view))?;
            let ctx = &self.ctx;
            ctx.CSSetConstantBuffers(0, Some(&[Some(constants.clone())]));
            ctx.CSSetShaderResources(0, Some(&[Some(src.view.clone()), Some(table.clone())]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
            ctx.CSSetShader(shader, None);
            let part = |from: u32, to: u32| D3D11_BOX { left: from, right: to, bottom: 1, back: 1, ..Default::default() };
            for i in 0..strips {
                let (y, h) = (i * rows, rows.min(src.h - i * rows));
                let params =
                    [src.x as u32, src.y as u32 + y, src.w, h, row, factor.to_bits(), limits[0], limits[1]];
                ctx.UpdateSubresource(&constants, 0, None, params.as_ptr().cast(), 0, 0);
                // The shader only ever sets this word.
                let flag = h * row;
                ctx.UpdateSubresource(&result, 0, Some(&part(flag, flag + 4)), [0u32].as_ptr().cast(), 0, 0);
                ctx.Dispatch(src.w.div_ceil(32), h.div_ceil(16), 1);
                ctx.CopySubresourceRegion(&staging, 0, y * row, 0, 0, &result, 0, Some(&part(0, flag)));
                let to = src.h * row + i * 4;
                ctx.CopySubresourceRegion(&staging, 0, to, 0, 0, &result, 0, Some(&part(flag, flag + 4)));
            }
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            ctx.CSSetShaderResources(0, Some(&[None, None]));
            ctx.Flush();
            let (row, strips) = (row as usize, strips as usize);
            Ok(Samples { size, row, strips, staging, ctx: ctx.clone(), start: OnceLock::new() })
        }
    }

    fn buffer(&self, bytes: u32, usage: D3D11_USAGE, bind: D3D11_BIND_FLAG, misc: D3D11_RESOURCE_MISC_FLAG) -> Result<ID3D11Buffer> {
        let access = if usage == D3D11_USAGE_STAGING { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 };
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: bytes,
            Usage: usage,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: access,
            MiscFlags: misc.0 as u32,
            ..Default::default()
        };
        let mut buffer = None;
        unsafe { self.d3d.CreateBuffer(&desc, None, Some(&mut buffer))? };
        Ok(buffer.unwrap())
    }
}

fn sampler(d3d: &ID3D11Device) -> Result<Sampler> {
    let values = hdr::samples();
    unsafe {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(values) as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: values.as_ptr().cast(), ..Default::default() };
        let view = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R16_UINT,
            ViewDimension: D3D_SRV_DIMENSION_BUFFER,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_SRV {
                    Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                    Anonymous2: D3D11_BUFFER_SRV_1 { NumElements: values.len() as u32 },
                },
            },
        };
        let (mut buffer, mut table) = (None, None);
        d3d.CreateBuffer(&desc, Some(&data), Some(&mut buffer))?;
        d3d.CreateShaderResourceView(&buffer.unwrap(), Some(&view), Some(&mut table))?;
        Ok((shader!(d3d, CreateComputeShader, "cs_samples"), table.unwrap()))
    }
}

/// A texture in main memory.
struct Staging {
    /// `None` only while it is dropped.
    tex: Option<ID3D11Texture2D>,
    ctx: ID3D11DeviceContext,
    mapped: bool,
}

impl Staging {
    fn tex(&self) -> &ID3D11Texture2D {
        self.tex.as_ref().unwrap()
    }

    /// Address of the first row and bytes from one row to the next.
    fn map(&mut self, flags: u32) -> Result<(usize, usize)> {
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.ctx.Map(self.tex(), 0, D3D11_MAP_READ, flags, Some(&mut map))? };
        self.mapped = true;
        Ok((map.pData as usize, map.RowPitch as usize))
    }

    fn unmap(&mut self) {
        if std::mem::take(&mut self.mapped) {
            unsafe { self.ctx.Unmap(self.tex(), 0) };
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.unmap();
        self.tex = None;
        // Otherwise the driver keeps this copy of the picture for a while.
        unsafe { self.ctx.Flush() };
    }
}

/// A picture that the graphics card copies to main memory on its own. Starting early hides the
/// time this takes: after a pause the connection to the card is slow, 4K needs up to 20 ms.
pub struct Readback {
    size: (u32, u32),
    staging: Staging,
}

impl Readback {
    /// Whether `wait` returns at once.
    pub fn is_done(&mut self) -> bool {
        let result = self.staging.map(D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32);
        self.staging.unmap();
        !matches!(result, Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING)
    }

    pub fn wait(mut self) -> Result<Pixels> {
        let (start, pitch) = self.staging.map(0)?;
        Ok(Pixels { size: self.size, start, pitch, _staging: self.staging })
    }
}

/// A picture in the memory that the graphics card has written it to, which is as fast to read as
/// any other. Belongs to no thread because `Gpu::new` protects the context.
pub struct Pixels {
    pub size: (u32, u32),
    /// Address of the first row and bytes from one row to the next.
    start: usize,
    pitch: usize,
    _staging: Staging,
}

impl Pixels {
    /// A row of a texture whose format has four values of type `T` per pixel.
    pub fn row<T: Copy>(&self, y: usize) -> &[T] {
        let row = self.size.0 as usize * 4;
        assert!(y < self.size.1 as usize && row * size_of::<T>() <= self.pitch);
        unsafe { std::slice::from_raw_parts((self.start + y * self.pitch) as *const T, row) }
    }

    /// Copies everything into a picture with `stride` values per row, whose first pixel to write
    /// is the first one of `out`. `copy` writes one row.
    pub fn copy_to<T: Copy + Send + Sync>(&self, out: &mut [T], stride: usize, copy: impl Fn(&mut [T], &[T]) + Sync) {
        let (row, h) = (self.size.0 as usize * 4, self.size.1 as usize);
        rows(&mut out[..(h - 1) * stride + row], stride, |y, out| copy(&mut out[..row], self.row(y)));
    }

    /// For `Gpu::read_peak`: whether the picture may have content for `hdr::has_content`. Finding
    /// out here saves reading all of it.
    pub fn exceeds_sdr(&self) -> bool {
        // Slightly less than 1.01 because the exact limit is rounded.
        f32::from_bits(unsafe { *(self.start as *const u32).add(1) }) > 1.005
    }
}

/// A picture as 12-bit samples, still in the memory that the graphics card wrote them to. Rows
/// have the upper eight bits of all samples first, then the lower four, both for eight pixels
/// at a time. The first of two samples is in the upper half of a byte.
pub struct Samples {
    pub size: (u32, u32),
    row: usize,
    strips: usize,
    staging: ID3D11Buffer,
    ctx: ID3D11DeviceContext,
    /// Where the memory starts, `None` if the graphics card is gone.
    start: OnceLock<Option<usize>>,
}

impl Samples {
    /// Waits for the graphics card if it is not done yet.
    fn start(&self) -> Option<usize> {
        *self.start.get_or_init(|| {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            loop {
                // Waiting inside of `Map` would hold up the other threads that draw.
                let flags = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
                match unsafe { self.ctx.Map(&self.staging, 0, D3D11_MAP_READ, flags, Some(&mut map)) } {
                    Ok(()) => return Some(map.pData as usize),
                    Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => std::thread::sleep(std::time::Duration::from_micros(200)),
                    Err(e) => {
                        crate::log!("no HDR version: {e}");
                        return None;
                    }
                }
            }
        })
    }

    /// Whether `hdr::has_content` is true for the region.
    pub fn bright(&self) -> bool {
        let end = self.row * self.size.1 as usize;
        self.start().is_some_and(|start| {
            let found = unsafe { std::slice::from_raw_parts((start + end) as *const u32, self.strips) };
            found.iter().any(|v| *v != 0)
        })
    }

    /// The upper and the lower bits of a row.
    pub fn row(&self, y: usize) -> Option<(&[u8], &[u8])> {
        assert!(y < self.size.1 as usize);
        let start = self.start()? + y * self.row;
        Some(unsafe { std::slice::from_raw_parts(start as *const u8, self.row) }.split_at(self.row / 3 * 2))
    }
}

impl Drop for Samples {
    fn drop(&mut self) {
        if let Some(Some(_)) = self.start.get() {
            unsafe { self.ctx.Unmap(&self.staging, 0) };
        }
    }
}

pub fn texture(
    d3d: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut tex))? };
    Ok(tex.unwrap())
}

pub fn srv(d3d: &ID3D11Device, tex: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
    let mut view = None;
    unsafe { d3d.CreateShaderResourceView(tex, None, Some(&mut view))? };
    Ok(view.unwrap())
}

/// The adapter that drives the primary monitor.
fn primary_adapter(factory: &IDXGIFactory2) -> Option<IDXGIAdapter1> {
    unsafe {
        for a in 0.. {
            let adapter = factory.EnumAdapters1(a).ok()?;
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                let Ok(desc) = output.GetDesc() else { continue };
                let r = desc.DesktopCoordinates;
                if desc.AttachedToDesktop.as_bool() && r.left == 0 && r.top == 0 {
                    return Some(adapter);
                }
            }
        }
    }
    None
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    src_origin: [i32; 2],
    src_size: [i32; 2],
    dst_size: [i32; 2],
    tiles: [i32; 2],
    white: f32,
    knee: f32,
    adapt: f32,
    mode: u32,
}

/// What to convert: a crop of a desktop texture.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub view: &'a ID3D11ShaderResourceView,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// scRGB value of SDR white for float sources, `None` for sources that are already SDR.
    pub white: Option<f32>,
}

/// Where the converted pixels go.
pub enum Target<'a> {
    Rgb(&'a ID3D11RenderTargetView),
    /// The planes of an NV12 texture, or of a P010 texture for `hdr`, which skips the tone mapping.
    Yuv { luma: &'a ID3D11RenderTargetView, chroma: &'a ID3D11RenderTargetView, hdr: bool },
}

type Views = (ID3D11ShaderResourceView, ID3D11UnorderedAccessView);

/// The bilateral grid of the tone mapping, see the shader.
struct Grid {
    tiles: [i32; 2],
    /// Pixels per cell, then how well the cells are connected.
    cells: [Views; 2],
    spread: [Views; 2],
    result: [Views; 2],
    /// Maximum over all pixels as float bits, then the value for `Gpu::exceeds_sdr`.
    global: Views,
    /// Index of the most recent result, for temporal blending.
    current: usize,
    fresh: bool,
}

pub struct ToneMapper {
    vs: ID3D11VertexShader,
    ps_rgb: ID3D11PixelShader,
    ps_luma: ID3D11PixelShader,
    ps_chroma: ID3D11PixelShader,
    cs_count: ID3D11ComputeShader,
    cs_connect: ID3D11ComputeShader,
    cs_spread: [ID3D11ComputeShader; 2],
    cs_smooth: ID3D11ComputeShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    grid: std::cell::RefCell<Option<Grid>>,
}

// Both also in the shader.
const TILE: i32 = 16;
const LEVELS: u32 = 8;
/// Steps for spreading the curve. Must reach as far as `REACH` in the shader.
const STEPS: usize = 24;

impl ToneMapper {
    pub fn new(d3d: &ID3D11Device) -> Result<Self> {
        unsafe {
            let (mut params, mut sampler) = (None, None);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            d3d.CreateBuffer(&desc, None, Some(&mut params))?;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            d3d.CreateSamplerState(&desc, Some(&mut sampler))?;
            Ok(Self {
                vs: shader!(d3d, CreateVertexShader, "vs_main"),
                ps_rgb: shader!(d3d, CreatePixelShader, "ps_rgb"),
                ps_luma: shader!(d3d, CreatePixelShader, "ps_luma"),
                ps_chroma: shader!(d3d, CreatePixelShader, "ps_chroma"),
                cs_count: shader!(d3d, CreateComputeShader, "cs_count"),
                cs_connect: shader!(d3d, CreateComputeShader, "cs_connect"),
                cs_spread: [
                    shader!(d3d, CreateComputeShader, "cs_spread"),
                    shader!(d3d, CreateComputeShader, "cs_spread_diagonal"),
                ],
                cs_smooth: shader!(d3d, CreateComputeShader, "cs_smooth"),
                params: params.unwrap(),
                sampler: sampler.unwrap(),
                grid: Default::default(),
            })
        }
    }

    /// Converts `src` into `dst`. `adapt` below 1 blends the tone mapping with that of the
    /// previous call so exposure does not pump in recordings.
    pub fn convert(
        &self,
        d3d: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: Source,
        dst: Target,
        dst_size: (u32, u32),
        adapt: f32,
    ) -> Result<()> {
        unsafe {
            let tiles = [(src.w as i32 + TILE - 1) / TILE, (src.h as i32 + TILE - 1) / TILE];
            let mode = match (&dst, src.white) {
                (_, None) => 0,
                (Target::Yuv { hdr: true, .. }, _) => 2,
                _ => 1,
            };
            let mut grid = self.grid.borrow_mut();
            if mode == 1 && grid.as_ref().is_none_or(|g| g.tiles != tiles) {
                *grid = Some(Grid::new(d3d, tiles)?);
            }
            let first = grid.as_ref().is_none_or(|g| g.fresh);
            let params = Params {
                src_origin: [src.x, src.y],
                src_size: [src.w as i32, src.h as i32],
                dst_size: [dst_size.0 as i32, dst_size.1 as i32],
                tiles,
                white: src.white.unwrap_or(1.0),
                knee: 0.8,
                adapt: if first { 1.0 } else { adapt },
                mode,
            };
            ctx.UpdateSubresource(&self.params, 0, None, (&raw const params).cast(), 0, 0);
            let cb = [Some(self.params.clone())];
            let mut result = None;
            if mode == 1 {
                let g = grid.as_mut().unwrap();
                ctx.CSSetConstantBuffers(0, Some(&cb));
                let groups = ((tiles[0] as u32).div_ceil(8), (tiles[1] as u32).div_ceil(8));
                ctx.ClearUnorderedAccessViewUint(&g.global.1, &[0; 4]);
                // Inputs in the order of the registers t0 to t4, outputs u0 to u2.
                let pass = |cs: &ID3D11ComputeShader, inputs: [Option<&ID3D11ShaderResourceView>; 5], outputs: [Option<&Views>; 3]| {
                    ctx.CSSetUnorderedAccessViews(0, 3, Some(outputs.map(|v| v.map(|v| v.1.clone())).as_ptr()), None);
                    ctx.CSSetShaderResources(0, Some(&inputs.map(|v| v.cloned())));
                    ctx.CSSetShader(cs, None);
                    ctx.Dispatch(groups.0, groups.1, 1);
                    ctx.CSSetUnorderedAccessViews(0, 3, Some([None, None, None].as_ptr()), None);
                    ctx.CSSetShaderResources(0, Some(&[None, None, None, None, None]));
                };
                let (peak, cells) = (Some(&g.global.0), Some(&g.cells[1].0));
                pass(&self.cs_count, [Some(src.view), None, None, None, None], [None, Some(&g.global), Some(&g.cells[0])]);
                pass(&self.cs_connect, [None, None, None, peak, Some(&g.cells[0].0)], [Some(&g.spread[1]), None, Some(&g.cells[1])]);
                // The first step would only find the highlights themselves.
                for i in 1..STEPS {
                    let (from, to) = (&g.spread[i % 2], &g.spread[(i + 1) % 2]);
                    pass(&self.cs_spread[i % 2], [None, Some(&from.0), None, peak, cells], [Some(to), None, None]);
                }
                let (last, next) = (&g.spread[STEPS % 2], 1 - g.current);
                let previous = Some(&g.result[g.current].0);
                pass(&self.cs_smooth, [None, Some(&last.0), previous, peak, cells], [Some(&g.result[next]), None, None]);
                g.current = next;
                g.fresh = false;
                result = Some(g.result[next].0.clone());
            }

            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.RSSetState(None);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.PSSetConstantBuffers(0, Some(&cb));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let draw = |ps: &ID3D11PixelShader, rtv: &ID3D11RenderTargetView, w: u32, h: u32| {
                ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: w as f32,
                    Height: h as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                ctx.PSSetShaderResources(0, Some(&[Some(src.view.clone()), result.clone()]));
                ctx.PSSetShader(ps, None);
                ctx.Draw(3, 0);
            };
            match dst {
                Target::Rgb(rtv) => draw(&self.ps_rgb, rtv, dst_size.0, dst_size.1),
                Target::Yuv { luma, chroma, .. } => {
                    draw(&self.ps_luma, luma, dst_size.0, dst_size.1);
                    draw(&self.ps_chroma, chroma, dst_size.0 / 2, dst_size.1 / 2);
                }
            }
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            ctx.OMSetRenderTargets(Some(&[None]), None);
            Ok(())
        }
    }
}

impl Grid {
    fn new(d3d: &ID3D11Device, tiles: [i32; 2]) -> Result<Self> {
        let bind = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS;
        let create = |w, h, format| -> Result<Views> {
            let tex = texture(d3d, w, h, format, bind)?;
            let mut uav = None;
            unsafe { d3d.CreateUnorderedAccessView(&tex, None, Some(&mut uav))? };
            Ok((srv(d3d, &tex)?, uav.unwrap()))
        };
        let pair = |format| -> Result<[Views; 2]> {
            let (w, h) = (tiles[0] as u32, tiles[1] as u32 * LEVELS);
            Ok([create(w, h, format)?, create(w, h, format)?])
        };
        Ok(Self {
            tiles,
            cells: pair(DXGI_FORMAT_R32G32_FLOAT)?,
            spread: pair(DXGI_FORMAT_R32_FLOAT)?,
            result: pair(DXGI_FORMAT_R32_FLOAT)?,
            global: create(2, 1, DXGI_FORMAT_R32_UINT)?,
            current: 0,
            fresh: true,
        })
    }
}
