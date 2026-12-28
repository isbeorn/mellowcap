//! Video playback for the editor through the Media Foundation media engine, plus trimming
//! and GIF export.

use crate::gpu::{Gpu, Source, Target, ToneMapper, create_device, srv, texture};
use crate::hdr::{self, Hdr};
use crate::image::Image;
use crate::settings::tr;
use std::cell::Cell;
use std::path::Path;
use windows::Foundation::PropertyValue;
use windows::Media::MediaProperties::MediaEncodingProfile;
use windows::Media::Transcoding::MediaTranscoder;
use windows::Storage::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::core::*;

/// Media engine events are not needed: the editor polls while a video is open.
#[implement(IMFMediaEngineNotify)]
struct Notify;

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, _: u32, _: usize, _: u32) -> Result<()> {
        Ok(())
    }
}

pub struct Player {
    engine: IMFMediaEngine,
    /// Own device: the media engine renders from its worker threads.
    d3d: ID3D11Device,
    ctx: ID3D11DeviceContext,
    frame: std::cell::RefCell<Option<Frame>>,
    /// For HDR videos, with the scRGB value of SDR white.
    tonemapper: Option<(ToneMapper, f32)>,
    /// The engine has a picture that `update` did not fetch yet.
    pending: Cell<bool>,
    pub size: Cell<(u32, u32)>,
}

struct Frame {
    tex: ID3D11Texture2D,
    /// Receives the frames of HDR videos in scRGB before they are converted into `tex`.
    light: Option<ID3D11Texture2D>,
    /// The same texture opened on the UI device.
    bitmap: ID2D1Bitmap1,
}

impl Player {
    pub fn open(path: &Path) -> Result<Player> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let (d3d, ctx) = create_device(None, true)?;
            // The media engine would show HDR videos far too dark.
            let tonemapper =
                if is_hdr(path) { Some((ToneMapper::new(&d3d)?, hdr::white_of(path))) } else { None };
            let _ = d3d.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(&d3d, token)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs = attrs.unwrap();
            let notify: IMFMediaEngineNotify = Notify.into();
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
            let format = if tonemapper.is_some() { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, format.0 as u32)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine = factory.CreateInstance(0, &attrs)?;
            engine.SetSource(&BSTR::from(path.to_string_lossy().as_ref()))?;
            Ok(Player { engine, d3d, ctx, frame: Default::default(), tonemapper, pending: Cell::new(false), size: Cell::new((0, 0)) })
        }
    }

    pub fn failed(&self) -> bool {
        unsafe { self.engine.GetError().is_ok() }
    }

    /// Whether there is a new picture, after opening and seeking also while paused.
    pub fn poll(&self) -> bool {
        let mut time = 0;
        // The safe wrapper hides that S_FALSE means "nothing new". Copying then gives a blank picture.
        let mut tick = || unsafe { (Interface::vtable(&self.engine).OnVideoStreamTick)(self.engine.as_raw(), &mut time) };
        let ready = unsafe { self.engine.GetReadyState() } >= MF_MEDIA_ENGINE_READY_HAVE_CURRENT_DATA.0 as u16;
        if ready && !self.pending.get() {
            self.pending.set(tick() == S_OK);
        }
        self.pending.get()
    }

    /// Lets the GPU finish, because the UI device reads the picture without waiting for this one.
    fn finish(&self) -> Result<()> {
        unsafe {
            let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            let mut query = None;
            self.d3d.CreateQuery(&desc, Some(&mut query))?;
            let query = query.unwrap();
            self.ctx.End(&query);
            self.ctx.Flush();
            let (mut done, began) = (BOOL(0), std::time::Instant::now());
            while !done.as_bool() && began.elapsed().as_millis() < 50 {
                std::thread::yield_now();
                self.ctx.GetData(&query, Some(&raw mut done as *mut _), size_of::<BOOL>() as u32, 0)?;
            }
            Ok(())
        }
    }

    /// Fetches the current picture. Returns true if there is a new one.
    pub fn update(&self, dc: &ID2D1DeviceContext, ui: &ID3D11Device) -> Result<bool> {
        unsafe {
            if !self.poll() {
                return Ok(false);
            }
            let (mut w, mut h) = (0, 0);
            self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h))?;
            if w == 0 || h == 0 {
                return Ok(false);
            }
            self.pending.set(false);
            let mut frame = self.frame.borrow_mut();
            if self.size.get() != (w, h) || frame.is_none() {
                *frame = Some(Frame::new(&self.d3d, ui, dc, w, h, self.tonemapper.is_some())?);
                self.size.set((w, h));
            }
            let area = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            let Frame { tex, light, .. } = frame.as_ref().unwrap();
            self.engine.TransferVideoFrame(light.as_ref().unwrap_or(tex), None, &area, None)?;
            if let (Some(light), Some((tonemapper, white))) = (light, &self.tonemapper) {
                let mut rtv = None;
                self.d3d.CreateRenderTargetView(tex, None, Some(&mut rtv))?;
                let source = Source { view: &srv(&self.d3d, light)?, x: 0, y: 0, w, h, white: Some(*white) };
                // Follows changes slowly during playback, like recordings do.
                let adapt = if self.is_playing() { 0.12 } else { 1.0 };
                tonemapper.convert(&self.d3d, &self.ctx, source, Target::Rgb(&rtv.unwrap()), (w, h), adapt)?;
            }
            self.finish()?;
            Ok(true)
        }
    }

    pub fn bitmap(&self) -> Option<ID2D1Bitmap1> {
        self.frame.borrow().as_ref().map(|f| f.bitmap.clone())
    }

    pub fn is_playing(&self) -> bool {
        unsafe { !self.engine.IsPaused().as_bool() && !self.engine.IsEnded().as_bool() }
    }

    pub fn toggle(&self) {
        unsafe {
            let _ = if self.is_playing() { self.engine.Pause() } else { self.engine.Play() };
        }
    }

    pub fn pause(&self) {
        let _ = unsafe { self.engine.Pause() };
    }

    pub fn time(&self) -> f64 {
        unsafe { self.engine.GetCurrentTime() }
    }

    pub fn duration(&self) -> f64 {
        let d = unsafe { self.engine.GetDuration() };
        if d.is_finite() { d } else { 0.0 }
    }

    pub fn seek(&self, t: f64) {
        let _ = unsafe { self.engine.SetCurrentTime(t.clamp(0.0, self.duration())) };
    }

    pub fn is_muted(&self) -> bool {
        unsafe { self.engine.GetMuted().as_bool() }
    }

    pub fn set_muted(&self, on: bool) {
        let _ = unsafe { self.engine.SetMuted(on) };
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
            let _ = MFShutdown();
        }
    }
}

impl Frame {
    fn new(d3d: &ID3D11Device, ui: &ID3D11Device, dc: &ID2D1DeviceContext, w: u32, h: u32, hdr: bool) -> Result<Frame> {
        unsafe {
            let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            let light = if hdr { Some(texture(d3d, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, bind)?) } else { None };
            let probe = texture(d3d, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            probe.GetDesc(&mut desc);
            desc.Width = w;
            desc.Height = h;
            desc.BindFlags = bind.0 as u32;
            desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED.0 as u32;
            let mut tex = None;
            d3d.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            let handle = tex.cast::<IDXGIResource>()?.GetSharedHandle()?;
            let mut opened: Option<ID3D11Texture2D> = None;
            ui.OpenSharedResource(handle, &mut opened)?;
            let surface: IDXGISurface = opened.unwrap().cast()?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            Ok(Frame { tex, light, bitmap: dc.CreateBitmapFromDxgiSurface(&surface, Some(&props))? })
        }
    }
}

/// Whether the video is in BT.2020 PQ, like our own HDR recordings.
pub fn is_hdr(path: &Path) -> bool {
    let transfer = || unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
        reader.GetNativeMediaType(VIDEO, 0)?.GetUINT32(&MF_MT_TRANSFER_FUNCTION)
    };
    unsafe {
        let started = MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok();
        let hdr = transfer().is_ok_and(|t| t == MFVideoTransFunc_2084.0 as u32);
        if started {
            let _ = MFShutdown();
        }
        hdr
    }
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Length in seconds.
#[cfg(test)]
pub fn duration(path: &Path) -> Result<f64> {
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.join()?;
    Ok(file.Properties()?.GetVideoPropertiesAsync()?.join()?.Duration()?.Duration as f64 / 1e7)
}

/// Writes the part of `src` between two times (seconds) to `dst`. Blocks, runs on a worker.
pub fn trim(src: &Path, dst: &Path, from: f64, to: f64) -> Result<()> {
    let ticks = |s: f64| windows::Foundation::TimeSpan { Duration: (s * 1e7) as i64 };
    std::fs::write(dst, [])?;
    let input = StorageFile::GetFileFromPathAsync(&HSTRING::from(src))?.join()?;
    let output = StorageFile::GetFileFromPathAsync(&HSTRING::from(dst))?.join()?;
    let profile = MediaEncodingProfile::CreateFromFileAsync(&input)?.join()?;
    // The average of the source is too low when most of it stood still.
    let video = profile.Video()?;
    let wanted = crate::recorder::bitrate(video.Width()?, video.Height()?);
    video.SetBitrate(video.Bitrate()?.max(wanted))?;
    if is_hdr(src) {
        // The profile of the source misses these. 2 stands for 10 bits in both HEVC and AV1.
        video.SetProfileId(2)?;
        let properties = video.Properties()?;
        for (key, value) in [
            (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0),
            (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0),
            (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0),
            (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
        ] {
            properties.Insert(key, &PropertyValue::CreateUInt32(value as u32)?)?;
        }
    }
    let transcoder = MediaTranscoder::new()?;
    transcoder.SetHardwareAccelerationEnabled(true)?;
    transcoder.SetTrimStartTime(ticks(from))?;
    // Measured from the start, unlike the documentation says.
    transcoder.SetTrimStopTime(ticks(to))?;
    let prepared = transcoder.PrepareFileTranscodeAsync(&input, &output, &profile)?.join()?;
    if !prepared.CanTranscode()? {
        let _ = std::fs::remove_file(dst);
        return Err(Error::new(E_FAIL, "this video cannot be trimmed"));
    }
    prepared.TranscodeAsync()?.join()?;
    if let Some(white) = hdr::read_white(src) {
        let _ = hdr::write_white(dst, white);
    }
    Ok(())
}

/// Exports up to 30 seconds as an animated GIF. Blocks, runs on a worker.
pub fn export_gif(src: &Path, dst: &Path, high: bool) -> Result<()> {
    const LIMIT: i64 = 30 * 10_000_000;
    let (step, max_side) = if high { (10_000_000 / 20, 1280) } else { (10_000_000 / 10, 720) };
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(src), &attrs)?;
        let stream = VIDEO;
        // Windows would tint HDR videos on the way to RGB.
        let hdr = if is_hdr(src) { Some((Gpu::new()?, hdr::white_of(src))) } else { None };
        let native = reader.GetNativeMediaType(stream, 0)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((native >> 32) as u32, native as u32);
        let f = (max_side as f64 / w.max(h) as f64).min(1.0);
        let (gw, gh) = (((w as f64 * f) as u32).max(1), ((h as f64 * f) as u32).max(1));
        let want = MFCreateMediaType()?;
        want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        want.SetGUID(&MF_MT_SUBTYPE, if hdr.is_some() { &MFVideoFormat_P010 } else { &MFVideoFormat_RGB32 })?;
        reader.SetCurrentMediaType(stream, None, &want)?;
        let pitch = reader.GetCurrentMediaType(stream)?.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(w * 2);

        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let file = wic.CreateStream()?;
        file.InitializeFromFilename(&HSTRING::from(dst), GENERIC_WRITE.0)?;
        let enc = wic.CreateEncoder(&GUID_ContainerFormatGif, std::ptr::null())?;
        enc.Initialize(&file, WICBitmapEncoderNoCache)?;
        // The Netscape extension makes the animation loop forever.
        let global = enc.GetMetadataQueryWriter()?;
        global.SetMetadataByName(w!("/appext/Application"), &bytes_variant(b"NETSCAPE2.0"))?;
        global.SetMetadataByName(w!("/appext/Data"), &bytes_variant(&[3, 1, 0, 0]))?;

        let mut pending: Option<(i64, Image)> = None;
        let write = |img: &Image, duration: i64| -> Result<()> {
            let source = wic.CreateBitmapFromMemory(
                img.width,
                img.height,
                &GUID_WICPixelFormat32bppBGR,
                img.stride() as u32,
                &img.data,
            )?;
            let scaler = wic.CreateBitmapScaler()?;
            scaler.Initialize(&source, gw, gh, WICBitmapInterpolationModeFant)?;
            let mut small = Image::new(gw, gh);
            let stride = small.stride() as u32;
            scaler.CopyPixels(std::ptr::null(), stride, &mut small.data)?;
            let indexed = crate::palette::index(&small);
            let colors: Vec<u32> =
                indexed.palette.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255])).collect();
            let palette = wic.CreatePalette()?;
            palette.InitializeCustom(&colors)?;
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.unwrap();
            frame.Initialize(None)?;
            frame.SetSize(gw, gh)?;
            let mut format = GUID_WICPixelFormat8bppIndexed;
            frame.SetPixelFormat(&mut format)?;
            frame.SetPalette(&palette)?;
            let delay = ((duration + 50_000) / 100_000).clamp(2, 65_535) as u16;
            frame.GetMetadataQueryWriter()?.SetMetadataByName(w!("/grctlext/Delay"), &PROPVARIANT::from(delay))?;
            frame.WritePixels(gh, gw, &indexed.pixels)?;
            frame.Commit()
        };
        let mut end = 0;
        loop {
            let (mut flags, mut time, mut sample) = (0, 0, None);
            reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || time > LIMIT {
                break;
            }
            let Some(sample) = sample else { continue };
            end = time;
            if let Some((t, img)) = &pending {
                if time - t < step {
                    continue;
                }
                write(img, time - t)?;
            }
            let img = match &hdr {
                Some((gpu, white)) => read_p010(&sample, pitch as usize, gpu, *white, w, h)?,
                None => read_rgb32(&sample, w, h)?,
            };
            pending = Some((time, img));
        }
        if let Some((t, img)) = &pending {
            write(img, (end - t).max(step))?;
        }
        enc.Commit()?;
        let _ = MFShutdown();
        Ok(())
    }
}

/// VT_UI1 | VT_VECTOR
fn bytes_variant(bytes: &[u8]) -> PROPVARIANT {
    unsafe {
        let p = CoTaskMemAlloc(bytes.len()) as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let mut v = PROPVARIANT::default();
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = windows::Win32::System::Variant::VARENUM(0x1011);
        inner.Anonymous.caub = CAUB { cElems: bytes.len() as u32, pElems: p };
        v
    }
}

fn read_p010(sample: &IMFSample, pitch: usize, gpu: &Gpu, white: f32, w: u32, h: u32) -> Result<Image> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut p, None, Some(&mut len))?;
        let data = hdr::from_p010(std::slice::from_raw_parts(p, len as usize), pitch, (w, h));
        buffer.Unlock()?;
        hdr::to_sdr(gpu, (w, h), &Hdr::new(white, data))
    }
}

fn read_rgb32(sample: &IMFSample, w: u32, h: u32) -> Result<Image> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut img = Image::new(w, h);
        let row = img.stride();
        if let Ok(b) = buffer.cast::<IMF2DBuffer>() {
            let (mut p, mut pitch) = (std::ptr::null_mut(), 0);
            b.Lock2D(&mut p, &mut pitch)?;
            for y in 0..h as usize {
                let src = p.offset(y as isize * pitch as isize);
                std::ptr::copy_nonoverlapping(src, img.data[y * row..].as_mut_ptr(), row);
            }
            b.Unlock2D()?;
        } else {
            let (mut p, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut p, None, Some(&mut len))?;
            let n = img.data.len().min(len as usize);
            std::ptr::copy_nonoverlapping(p, img.data.as_mut_ptr(), n);
            buffer.Unlock()?;
        }
        Ok(img)
    }
}

pub fn format_time(t: f64) -> String {
    let s = t.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn error_text() -> &'static str {
    tr("This video can't be played", "Dieses Video kann nicht wiedergegeben werden")
}
