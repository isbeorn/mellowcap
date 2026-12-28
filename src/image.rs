//! CPU-side images: compositing, PNG encoding and WIC decoding/encoding.

use crate::deflate::idat;
use crate::hdr::Hdr;
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::core::*;

/// Tightly packed BGRA8, straight alpha.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Set if the picture has content that BGRA8 cannot hold.
    pub hdr: Option<Arc<Hdr>>,
}

/// A picture whose rows don't have to be in one piece.
pub trait Picture: Send + Sync {
    fn size(&self) -> (u32, u32);
    /// No pixel is transparent. The fourth value of all of them means nothing then.
    fn is_opaque(&self) -> bool;
    /// BGRA8 with straight alpha.
    fn row(&self, y: usize) -> Cow<'_, [u8]>;
    fn hdr(&self) -> Option<&Hdr>;
}

impl Picture for Image {
    fn size(&self) -> (u32, u32) {
        self.size()
    }

    fn is_opaque(&self) -> bool {
        self.is_opaque()
    }

    fn row(&self, y: usize) -> Cow<'_, [u8]> {
        self.data[y * self.stride()..][..self.stride()].into()
    }

    fn hdr(&self) -> Option<&Hdr> {
        self.hdr.as_deref()
    }
}

/// Copies BGRA8 pixels without their fourth value. The desktop has no transparency, whatever
/// that says.
pub fn copy_opaque(to: &mut [u8], from: &[u8]) {
    for (o, p) in to.as_chunks_mut().0.iter_mut().zip(from.as_chunks().0) {
        *o = (u32::from_le_bytes(*p) | 0xff00_0000).to_le_bytes();
    }
}

/// The 8-bit side of a picture as a PNG file.
pub fn to_png(img: &dyn Picture) -> Vec<u8> {
    let opaque = img.is_opaque();
    let bpp = if opaque { 3 } else { 4 };
    let convert = |y: usize, out: &mut [u8]| {
        let row = img.row(y);
        let row = row.as_chunks::<4>().0.iter();
        if opaque {
            out.as_chunks_mut().0.iter_mut().zip(row).for_each(|(o, p)| *o = [p[2], p[1], p[0]]);
        } else {
            out.as_chunks_mut().0.iter_mut().zip(row).for_each(|(o, p)| *o = [p[2], p[1], p[0], p[3]]);
        }
    };
    let (w, h) = img.size();
    let data = idat(h as usize, w as usize * bpp, bpp, convert);
    let mut out = Vec::with_capacity(data.len() + 1024);
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    enc.set_depth(png::BitDepth::Eight);
    enc.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = enc.write_header().expect("PNG header");
    writer.write_chunk(png::chunk::IDAT, &data).expect("PNG data");
    writer.finish().expect("PNG trailer");
    out
}

/// Copies a picture with four values per pixel into another one with its top left corner at
/// (x, y), clipped. Sizes are width and height.
pub fn blit<T: Copy>(dst: &mut [T], to: (u32, u32), src: &[T], from: (u32, u32), x: i32, y: i32) {
    let x0 = x.max(0);
    let x1 = (x + from.0 as i32).min(to.0 as i32);
    if x1 <= x0 {
        return;
    }
    for row in 0..from.1 as i32 {
        let dy = y + row;
        if dy < 0 || dy >= to.1 as i32 {
            continue;
        }
        let n = (x1 - x0) as usize * 4;
        let s = (row as usize * from.0 as usize + (x0 - x) as usize) * 4;
        let d = (dy as usize * to.0 as usize + x0 as usize) * 4;
        dst[d..d + n].copy_from_slice(&src[s..s + n]);
    }
}

/// Runs `f` for every row of `out`, on several threads if there is enough to do.
pub fn rows<T: Send>(out: &mut [T], row: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8)).min(size_of_val(out) >> 20);
    if threads < 2 {
        return out.chunks_mut(row).enumerate().for_each(|(y, r)| f(y, r));
    }
    let block = (out.len() / row).div_ceil(threads);
    std::thread::scope(|s| {
        for (i, part) in out.chunks_mut(block * row).enumerate() {
            let f = &f;
            s.spawn(move || part.chunks_mut(row).enumerate().for_each(|(y, r)| f(i * block + y, r)));
        }
    });
}

impl Image {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, data: vec![0; width as usize * height as usize * 4], hdr: None }
    }

    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = y as usize * self.stride() + x as usize * 4;
        self.data[i..i + 4].try_into().unwrap()
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn is_opaque(&self) -> bool {
        // Blocks without early exit let the compiler use vector instructions.
        let all = |block: &[u8]| block.as_chunks().0.iter().fold(u32::MAX, |all, p| all & u32::from_le_bytes(*p));
        self.data.chunks(4096).all(|block| all(block) >= 0xff00_0000)
    }

    /// Copies the 8-bit side of `src` into this image with its top left corner at (x, y), clipped.
    pub fn blit(&mut self, src: &Image, x: i32, y: i32) {
        let size = self.size();
        blit(&mut self.data, size, &src.data, src.size(), x, y);
    }

    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Image {
        let mut out = Image::new(w, h);
        let (x, y) = (-(x as i32), -(y as i32));
        out.blit(self, x, y);
        out.hdr = self.hdr.as_ref().map(|hdr| {
            let mut data = vec![0; out.data.len()];
            blit(&mut data, (w, h), &hdr.data, self.size(), x, y);
            Arc::new(Hdr::new(hdr.white, data))
        });
        out
    }

    /// Saves the 8-bit side in the format given by the file extension.
    pub fn save(&self, path: &Path) -> Result<()> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("png").to_ascii_lowercase();
        let container = match ext.as_str() {
            "jpg" | "jpeg" | "jpe" | "jfif" => GUID_ContainerFormatJpeg,
            "bmp" | "dib" => GUID_ContainerFormatBmp,
            "gif" => GUID_ContainerFormatGif,
            "tif" | "tiff" => GUID_ContainerFormatTiff,
            _ => return std::fs::write(path, to_png(self)).map_err(Into::into),
        };
        unsafe {
            let wic = wic_factory()?;
            let stream = wic.CreateStream()?;
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
            let enc = wic.CreateEncoder(&container, std::ptr::null())?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.unwrap();
            frame.Initialize(None)?;
            frame.SetSize(self.width, self.height)?;
            let bmp = wic.CreateBitmapFromMemory(
                self.width,
                self.height,
                &GUID_WICPixelFormat32bppBGRA,
                self.stride() as u32,
                &self.data,
            )?;
            // WriteSource converts to whatever the encoder supports best.
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format)?;
            let source = WICConvertBitmapSource(&format, &bmp)?;
            frame.WriteSource(&source, std::ptr::null())?;
            frame.Commit()?;
            enc.Commit()
        }
    }

    pub fn load(path: &Path) -> Result<Image> {
        unsafe {
            let wic = wic_factory()?;
            let dec = wic.CreateDecoderFromFilename(
                &HSTRING::from(path),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = dec.GetFrame(0)?;
            let conv = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
            let (mut w, mut h) = (0, 0);
            conv.GetSize(&mut w, &mut h)?;
            let mut img = Image::new(w, h);
            conv.CopyPixels(std::ptr::null(), w * 4, &mut img.data)?;
            Ok(img)
        }
    }
}

fn wic_factory() -> Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}
