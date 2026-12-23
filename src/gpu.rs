//! Shared D3D11 / Direct2D / DirectComposition devices and the HDR to SDR converter.

use crate::image::{Image, rows};
use std::rc::Rc;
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

pub struct Gpu {
    pub d3d: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub adapter_luid: LUID,
    pub d2d_factory: ID2D1Factory1,
    pub d2d: ID2D1Device,
    pub dwrite: IDWriteFactory,
    pub dcomp: IDCompositionDevice,
    pub tonemapper: ToneMapper,
}

/// Creates a D3D11 device on `adapter`, or on the default adapter with a WARP fallback.
pub fn create_device(adapter: Option<&IDXGIAdapter1>, video: bool) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    if video {
        flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    }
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
            let adapter_luid = dxgi_device.GetAdapter()?.GetDesc()?.AdapterLuid;
            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = d2d_factory.CreateDevice(&dxgi_device)?;
            let dwrite = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let dcomp = DCompositionCreateDevice(&dxgi_device)?;
            let tonemapper = ToneMapper::new(&d3d)?;
            Ok(Self { d3d, ctx, adapter_luid, d2d_factory, d2d, dwrite, dcomp, tonemapper })
        }
    }

    /// Gives memory back that drivers, Direct2D and DirectComposition keep for reuse.
    pub fn trim(gpu: &mut Rc<Gpu>) {
        // DirectComposition keeps the surfaces of closed windows. All of our windows hold a
        // reference, so there are none if this one is unique.
        if let Some(gpu) = Rc::get_mut(gpu)
            && let Ok(device) = gpu.d3d.cast::<IDXGIDevice>()
            && let Ok(new) = unsafe { DCompositionCreateDevice(&device) }
        {
            gpu.dcomp = new;
        }
        gpu.tonemapper.grid.borrow_mut().take();
        gpu.release();
        // The same for what the heap keeps after all the threads that compressed a picture.
        let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
        let (data, size) = ((&raw const info).cast(), size_of_val(&info));
        let _ = unsafe { HeapSetInformation(None, HeapOptimizeResources, Some(data), size) };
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

    /// Converts to SDR and reads the result back.
    pub fn to_sdr(&self, src: Source) -> Result<Image> {
        let size = (src.w, src.h);
        let out = self.texture(src.w, src.h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET)?;
        let mut rtv = None;
        unsafe { self.d3d.CreateRenderTargetView(&out, None, Some(&mut rtv))? };
        self.tonemapper.convert(&self.d3d, &self.ctx, src, Target::Rgb(&rtv.unwrap()), size, 1.0)?;
        self.read_bgra(&out, 0, 0, size.0, size.1)
    }

    /// Whether the picture that `to_sdr` converted last may have content for `hdr::has_content`.
    /// Finding out here saves reading all of it.
    pub fn exceeds_sdr(&self) -> Result<bool> {
        let view = self.tonemapper.grid.borrow().as_ref().map(|g| g.global.0.clone()).ok_or_else(Error::empty)?;
        let tex = unsafe { view.GetResource()? }.cast()?;
        let bytes: Vec<u8> = self.read(&tex, DXGI_FORMAT_R32_UINT, 0, 0, 2, 1)?;
        // Slightly less than 1.01 because the exact limit is rounded.
        Ok(f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) > 1.005)
    }

    /// Reads a region of a texture whose format has four values of type `T` per pixel.
    pub fn read<T: Copy + Default + Send>(
        &self,
        tex: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<T>> {
        unsafe {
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
            self.d3d.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            let region = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
            self.ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, tex, 0, Some(&region));
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let row = w as usize * 4;
            let mut data = vec![T::default(); row * h as usize];
            let (start, pitch) = (map.pData as usize, map.RowPitch as usize);
            rows(&mut data, row, |y, out| {
                out.copy_from_slice(std::slice::from_raw_parts((start + y * pitch) as *const T, row));
            });
            self.ctx.Unmap(&staging, 0);
            // Otherwise the driver keeps this copy of the picture for a while.
            drop(staging);
            self.ctx.Flush();
            Ok(data)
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

macro_rules! shader {
    ($d3d:expr, $create:ident, $name:literal) => {{
        let mut out = None;
        $d3d.$create(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso")), None, Some(&mut out))?;
        out.unwrap()
    }};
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
                ctx.ClearUnorderedAccessViewFloat(&g.spread[0].1, &[0.0; 4]);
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
                pass(&self.cs_connect, [None, None, None, None, Some(&g.cells[0].0)], [None, None, Some(&g.cells[1])]);
                for i in 0..STEPS {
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
