//! Shared D3D11 / Direct2D / DirectComposition devices and the HDR to SDR converter.

use crate::image::Image;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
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

    /// Gives memory back that drivers and Direct2D keep for reuse.
    pub fn trim(&self) {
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
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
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
            let mut data = Vec::with_capacity(row * h as usize);
            for y in 0..h as usize {
                let src = (map.pData as *const u8).add(y * map.RowPitch as usize);
                data.extend_from_slice(std::slice::from_raw_parts(src, row));
            }
            self.ctx.Unmap(&staging, 0);
            Ok(Image { width: w, height: h, data })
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
    linear_src: u32,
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
    Nv12 { luma: &'a ID3D11RenderTargetView, chroma: &'a ID3D11RenderTargetView },
}

struct PeakMaps {
    tiles: [i32; 2],
    srv: [ID3D11ShaderResourceView; 4],
    uav: [ID3D11UnorderedAccessView; 4],
    /// 1x1 maximum over all tiles, as float bits.
    global: (ID3D11ShaderResourceView, ID3D11UnorderedAccessView),
    /// Index (2 or 3) of the most recent smoothed map, for temporal blending.
    current: usize,
    fresh: bool,
}

pub struct ToneMapper {
    vs: ID3D11VertexShader,
    ps_rgb: ID3D11PixelShader,
    ps_luma: ID3D11PixelShader,
    ps_chroma: ID3D11PixelShader,
    cs_peak: ID3D11ComputeShader,
    cs_dilate: ID3D11ComputeShader,
    cs_smooth: ID3D11ComputeShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    maps: std::cell::RefCell<Option<PeakMaps>>,
}

macro_rules! shader {
    ($d3d:expr, $create:ident, $name:literal) => {{
        let mut out = None;
        $d3d.$create(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso")), None, Some(&mut out))?;
        out.unwrap()
    }};
}

const TILE: i32 = 8;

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
                cs_peak: shader!(d3d, CreateComputeShader, "cs_peak"),
                cs_dilate: shader!(d3d, CreateComputeShader, "cs_dilate"),
                cs_smooth: shader!(d3d, CreateComputeShader, "cs_smooth"),
                params: params.unwrap(),
                sampler: sampler.unwrap(),
                maps: Default::default(),
            })
        }
    }

    /// Converts `src` into `dst`. `adapt` below 1 blends the local peaks with those of the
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
            let mut maps = self.maps.borrow_mut();
            if src.white.is_some() && maps.as_ref().is_none_or(|m| m.tiles != tiles) {
                *maps = Some(PeakMaps::new(d3d, tiles)?);
            }
            let first = maps.as_ref().is_none_or(|m| m.fresh);
            let params = Params {
                src_origin: [src.x, src.y],
                src_size: [src.w as i32, src.h as i32],
                dst_size: [dst_size.0 as i32, dst_size.1 as i32],
                tiles,
                white: src.white.unwrap_or(1.0),
                knee: 0.7,
                adapt: if first { 1.0 } else { adapt },
                linear_src: src.white.is_some() as u32,
            };
            ctx.UpdateSubresource(&self.params, 0, None, (&raw const params).cast(), 0, 0);
            let cb = [Some(self.params.clone())];
            let mut peak = None;
            if src.white.is_some() {
                let m = maps.as_mut().unwrap();
                ctx.CSSetConstantBuffers(0, Some(&cb));
                let groups = ((tiles[0] as u32).div_ceil(8), (tiles[1] as u32).div_ceil(8));
                let next = 5 - m.current;
                ctx.ClearUnorderedAccessViewUint(&m.global.1, &[0; 4]);
                let pass = |cs: &ID3D11ComputeShader, inputs: [Option<&ID3D11ShaderResourceView>; 4], out: usize, global: bool| {
                    let views = inputs.map(|v| v.cloned());
                    let outputs = [Some(m.uav[out].clone()), global.then(|| m.global.1.clone())];
                    ctx.CSSetUnorderedAccessViews(0, 2, Some(outputs.as_ptr()), None);
                    ctx.CSSetShaderResources(0, Some(&views));
                    ctx.CSSetShader(cs, None);
                    ctx.Dispatch(groups.0, groups.1, 1);
                    ctx.CSSetUnorderedAccessViews(0, 2, Some([None, None].as_ptr()), None);
                    ctx.CSSetShaderResources(0, Some(&[None, None, None, None]));
                };
                pass(&self.cs_peak, [Some(src.view), None, None, None], 0, true);
                pass(&self.cs_dilate, [None, Some(&m.srv[0]), None, Some(&m.global.0)], 1, false);
                pass(&self.cs_smooth, [None, Some(&m.srv[1]), Some(&m.srv[m.current]), None], next, false);
                m.current = next;
                m.fresh = false;
                peak = Some(m.srv[next].clone());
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
                ctx.PSSetShaderResources(0, Some(&[Some(src.view.clone()), peak.clone()]));
                ctx.PSSetShader(ps, None);
                ctx.Draw(3, 0);
            };
            match dst {
                Target::Rgb(rtv) => draw(&self.ps_rgb, rtv, dst_size.0, dst_size.1),
                Target::Nv12 { luma, chroma } => {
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

impl PeakMaps {
    fn new(d3d: &ID3D11Device, tiles: [i32; 2]) -> Result<Self> {
        let bind = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS;
        let create = |w, h, format| {
            let tex = texture(d3d, w, h, format, bind)?;
            let mut uav = None;
            unsafe { d3d.CreateUnorderedAccessView(&tex, None, Some(&mut uav))? };
            Ok::<_, Error>((srv(d3d, &tex)?, uav.unwrap()))
        };
        let mut views = Vec::new();
        for _ in 0..4 {
            views.push(create(tiles[0] as u32, tiles[1] as u32, DXGI_FORMAT_R32_FLOAT)?);
        }
        Ok(Self {
            tiles,
            srv: std::array::from_fn(|i| views[i].0.clone()),
            uav: std::array::from_fn(|i| views[i].1.clone()),
            global: create(1, 1, DXGI_FORMAT_R32_UINT)?,
            current: 2,
            fresh: true,
        })
    }
}
