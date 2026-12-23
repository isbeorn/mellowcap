//! The HDR side of a picture: its original brightness next to the 8-bit version, and the PNG
//! files that hold it.

use crate::capture;
use crate::gpu::{Gpu, Source, srv};
use crate::image::Image;
use crate::settings;
use crate::ui::srgb_to_linear;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::*;

/// Belongs to an `Image` of the same size, which also holds the transparency.
pub struct Hdr {
    /// scRGB value of SDR white.
    pub white: f32,
    /// scRGB half floats (linear, BT.709 primaries, 1.0 = 80 nits), RGBA. Alpha is unused.
    pub data: Vec<u16>,
}

/// scRGB value of SDR white for files that don't tell: that of the HDR monitor, where most of
/// them come from, or else 203 nits as in ITU-R BT.2408.
pub fn usual_white() -> f32 {
    let monitors = capture::monitors().unwrap_or_default();
    monitors.iter().find(|m| m.hdr).map_or(203.0 / 80.0, |m| m.white)
}

const WHITE_KEY: &str = "SDR white (cd/m2)";
/// BT.2020 primaries, PQ transfer function, RGB, full range.
const CICP: [u8; 4] = [9, 16, 0, 1];

const HALF_INFINITY: u16 = 0x7c00;

pub fn from_half(h: u16) -> f32 {
    let v = f32::from_bits((h as u32 & 0x7fff) << 13) * f32::from_bits(0x7780_0000);
    if h & 0x7fff > HALF_INFINITY {
        0.0
    } else if h & 0x8000 != 0 {
        -v
    } else {
        v
    }
}

pub fn to_half(v: f32) -> u16 {
    let bits = (v.abs().min(65504.0) * f32::from_bits(0x0780_0000)).to_bits();
    // Rounds to nearest, ties to even.
    let h = ((bits + 0xfff + ((bits >> 13) & 1)) >> 13) as u16;
    if v < 0.0 { h | 0x8000 } else { h }
}

/// PQ (SMPTE ST 2084) signal of a brightness in nits.
fn pq(nits: f32) -> f32 {
    let y = (nits / 10000.0).clamp(0.0, 1.0).powf(2610.0 / 16384.0);
    ((3424.0 / 4096.0 + 2413.0 / 128.0 * y) / (1.0 + 2392.0 / 128.0 * y)).powf(2523.0 / 32.0)
}

fn pq_to_nits(signal: f32) -> f32 {
    let e = signal.clamp(0.0, 1.0).powf(32.0 / 2523.0);
    10000.0 * ((e - 3424.0 / 4096.0).max(0.0) / (2413.0 / 128.0 - 2392.0 / 128.0 * e)).powf(16384.0 / 2610.0)
}

fn bt709_to_bt2020([r, g, b]: [f32; 3]) -> [f32; 3] {
    [
        0.627404 * r + 0.329283 * g + 0.043313 * b,
        0.069097 * r + 0.919540 * g + 0.011362 * b,
        0.016391 * r + 0.088013 * g + 0.895595 * b,
    ]
}

fn bt2020_to_bt709([r, g, b]: [f32; 3]) -> [f32; 3] {
    [
        1.660491 * r - 0.587641 * g - 0.072850 * b,
        -0.124550 * r + 1.132900 * g - 0.008349 * b,
        -0.018151 * r - 0.100579 * g + 1.118730 * b,
    ]
}

/// Whether any pixel is brighter than SDR can show. Colours that are only more saturated than sRGB,
/// such as Display P3 ones, exceed white in one channel by up to 23 % and do not count.
pub fn has_content(data: &[u16], white: f32) -> bool {
    // Positive half floats order like integers. The tolerance of 1 % covers their rounding.
    let (all, one) = (to_half(white * 1.01), to_half(white * 1.25));
    let above = |v: u16, limit: u16| v > limit && v <= HALF_INFINITY;
    let bright = |p: &[u16]| {
        (above(p[0], all) & above(p[1], all) & above(p[2], all))
            | above(p[0], one)
            | above(p[1], one)
            | above(p[2], one)
    };
    // Blocks without early exit let the compiler use vector instructions.
    data.chunks(1024).any(|block| {
        block.chunks_exact(4).fold(false, |any, p| any | bright(p))
    })
}

/// The 8-bit colours of a picture in the format of `Hdr::data`.
pub fn from_sdr(img: &Image, white: f32) -> Vec<u16> {
    let table: [u16; 256] = std::array::from_fn(|i| to_half(srgb_to_linear(i as f32 / 255.0) * white));
    img.data.chunks_exact(4).flat_map(|p| [table[p[2] as usize], table[p[1] as usize], table[p[0] as usize], 0]).collect()
}

/// Runs `f` for every row of `out` on several threads.
fn rows<T: Send>(out: &mut [T], row: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let block = (out.len() / row).div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (i, part) in out.chunks_mut(block * row).enumerate() {
            let f = &f;
            s.spawn(move || part.chunks_mut(row).enumerate().for_each(|(y, r)| f(i * block + y, r)));
        }
    });
}

/// A 16-bit PNG in BT.2020 PQ with absolute brightness. The samples have 12 significant bits,
/// more than eyes can tell apart, because the zeros below make the file a third smaller.
fn to_png(img: &Image, hdr: &Hdr) -> Vec<u8> {
    /// Samples by the half float bits of the brightness in nits.
    static SAMPLES: OnceLock<Vec<u16>> = OnceLock::new();
    let samples = SAMPLES.get_or_init(|| {
        (0..=HALF_INFINITY).map(|h| ((pq(from_half(h)) * 65535.0 / 16.0).round() as u16).min(4095) * 16).collect()
    });
    let opaque = img.is_opaque();
    let channels = if opaque { 3 } else { 4 };
    let (w, h) = (img.width as usize, img.height as usize);
    let mut raw = vec![0u8; w * h * channels * 2];
    rows(&mut raw, w * channels * 2, |y, row| {
        let i = y * w * 4;
        let source = hdr.data[i..i + w * 4].chunks_exact(4).zip(img.data[i..i + w * 4].chunks_exact(4));
        for (out, (p, sdr)) in row.chunks_exact_mut(channels * 2).zip(source) {
            // Nothing may stay behind in transparent areas.
            if sdr[3] == 0 {
                continue;
            }
            let c = bt709_to_bt2020([from_half(p[0]), from_half(p[1]), from_half(p[2])]);
            for (o, v) in out.chunks_exact_mut(2).zip(c) {
                o.copy_from_slice(&samples[to_half(v.max(0.0) * 80.0) as usize].to_be_bytes());
            }
            if !opaque {
                out[6..8].copy_from_slice(&[sdr[3]; 2]);
            }
        }
    });
    let brightest = raw.chunks_exact(channels * 2).flat_map(|p| p[..6].as_chunks::<2>().0).copied().map(u16::from_be_bytes).max();
    let peak = pq_to_nits(brightest.unwrap_or(0) as f32 / 65535.0);

    let mut out = Vec::with_capacity(raw.len() / 4 + 1024);
    let mut enc = png::Encoder::new(&mut out, img.width, img.height);
    enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    enc.set_depth(png::BitDepth::Sixteen);
    enc.add_text_chunk(WHITE_KEY.into(), (hdr.white * 80.0).to_string()).expect("PNG text");
    let mut writer = enc.write_header().expect("PNG header");
    writer.write_chunk(png::chunk::cICP, &CICP).expect("PNG colours");
    // Lets viewers fit the picture to their display. The average brightness is 0 for unknown.
    let light = [((peak * 10000.0) as u32).to_be_bytes(), [0; 4]].concat();
    writer.write_chunk(png::chunk::cLLI, &light).expect("PNG light level");
    writer.write_chunk(png::chunk::IDAT, &crate::deflate::idat(&raw, w * channels * 2, channels * 2)).expect("PNG data");
    writer.finish().expect("PNG trailer");
    out
}

/// Converts a video frame in limited range BT.2020 PQ to the format of `Hdr::data`. P010 has
/// 10-bit samples in the upper bits of 16, first the luma rows, then rows of half the height
/// with blue and red differences.
pub fn from_p010(bytes: &[u8], pitch: usize, (w, h): (u32, u32)) -> Vec<u16> {
    let light: Vec<f32> = (0..4096).map(|v| pq_to_nits(v as f32 / 4095.0) / 80.0).collect();
    let light = |v: f32| light[(v.clamp(0.0, 1.0) * 4095.0 + 0.5) as usize];
    // Decoders may add rows at the bottom.
    let coded = bytes.len() / pitch * 2 / 3;
    let at = |row: usize, x: usize| {
        let i = row * pitch + x * 2;
        (u16::from_le_bytes([bytes[i], bytes[i + 1]]) >> 6) as f32
    };
    let mut data = vec![0u16; w as usize * h as usize * 4];
    rows(&mut data, w as usize * 4, |y, out| {
        for (x, o) in out.chunks_exact_mut(4).enumerate() {
            let luma = (at(y, x) - 64.0) / 876.0;
            let blue = (at(coded + y / 2, x & !1) - 512.0) / 896.0 * 1.8814;
            let red = (at(coded + y / 2, x | 1) - 512.0) / 896.0 * 1.4746;
            let green = (0.0593 * blue + 0.2627 * red) / 0.6780;
            let c = bt2020_to_bt709([light(luma + red), light(luma - green), light(luma + blue)]);
            o[..3].copy_from_slice(&c.map(to_half));
        }
    });
    data
}

struct Loaded {
    size: (u32, u32),
    hdr: Hdr,
    alpha: Vec<u8>,
}

/// Reads a PNG file in BT.2020 PQ. `None` for all other files.
fn load(path: &Path) -> Option<Loaded> {
    let file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut reader = png::Decoder::new(file).read_info().ok()?;
    let info = reader.info();
    let code = info.coding_independent_code_points?;
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        _ => return None,
    };
    if (code.color_primaries, code.transfer_function) != (CICP[0], CICP[1]) || info.bit_depth != png::BitDepth::Sixteen {
        return None;
    }
    let size = (info.width, info.height);
    let white = info.uncompressed_latin1_text.iter().find(|t| t.keyword == WHITE_KEY);
    let white = white.and_then(|t| t.text.parse::<f32>().ok()).map(|w| w / 80.0).filter(|w| (0.5..=20.0).contains(w));
    let mut raw = vec![0; reader.output_buffer_size()?];
    reader.next_frame(&mut raw).ok()?;

    let light: Vec<f32> = (0..=u16::MAX).map(|v| pq_to_nits(v as f32 / 65535.0) / 80.0).collect();
    let at = |p: &[u8], i: usize| u16::from_be_bytes([p[i * 2], p[i * 2 + 1]]) as usize;
    let row = size.0 as usize * channels * 2;
    let mut data = vec![0u16; size.0 as usize * size.1 as usize * 4];
    rows(&mut data, size.0 as usize * 4, |y, out| {
        for (o, p) in out.chunks_exact_mut(4).zip(raw[y * row..][..row].chunks_exact(channels * 2)) {
            let c = bt2020_to_bt709([light[at(p, 0)], light[at(p, 1)], light[at(p, 2)]]);
            o[..3].copy_from_slice(&c.map(to_half));
        }
    });
    let alpha = raw.chunks_exact(channels * 2).map(|p| if channels == 4 { p[6] } else { 255 }).collect();
    Some(Loaded { size, hdr: Hdr { white: white.unwrap_or_else(usual_white), data }, alpha })
}

/// Where the HDR version of a saved picture goes.
fn sibling(path: &Path) -> PathBuf {
    path.with_file_name(format!("{} HDR.png", path.file_stem().unwrap_or_default().to_string_lossy()))
}

/// Saves the picture and next to it the HDR version if there is one. `ours` tells that both
/// files belong to this picture and may be replaced.
pub fn save(img: &Image, path: &Path, ours: bool) -> Result<()> {
    let Some(hdr) = &img.hdr else { return img.save(path) };
    let mut second = sibling(path);
    // The user has agreed to replace `path` at most, not a file that only has a similar name.
    if !ours && !path.exists() {
        let stem = second.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        second = settings::unique_path(path.parent().unwrap_or(Path::new(".")), &stem, "png");
    }
    std::thread::scope(|s| {
        let encoded = s.spawn(|| to_png(img, hdr));
        img.save(path)?;
        std::fs::write(&second, encoded.join().expect("PNG encoder")).map_err(Into::into)
    })
}

/// Whether two files were written at about the same time. Otherwise another program may have
/// changed one of them.
fn saved_together(a: &Path, b: &Path) -> bool {
    let time = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified());
    let (Ok(a), Ok(b)) = (time(a), time(b)) else { return false };
    a.duration_since(b).unwrap_or_else(|e| e.duration()) < Duration::from_secs(10)
}

/// Opens a picture together with its HDR version, whichever of the two files is given. Also
/// returns the path of the SDR file.
pub fn open(gpu: &Gpu, path: &Path) -> Result<(Image, PathBuf)> {
    let Some(file) = load(path) else {
        let mut img = Image::load(path)?;
        let second = sibling(path);
        if saved_together(path, &second)
            && let Some(file) = load(&second)
            && file.size == (img.width, img.height)
        {
            img.hdr = Some(Arc::new(file.hdr));
        }
        return Ok((img, path.into()));
    };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let first = stem.strip_suffix(" HDR").map(|s| path.with_file_name(format!("{s}.png")));
    if let Some(first) = &first
        && saved_together(first, path)
        && let Ok(img) = Image::load(first)
        && file.size == (img.width, img.height)
    {
        return Ok((Image { hdr: Some(Arc::new(file.hdr)), ..img }, first.clone()));
    }
    let mut img = to_sdr(gpu, file.size, &file.hdr)?;
    img.data.iter_mut().skip(3).step_by(4).zip(file.alpha).for_each(|(a, v)| *a = v);
    img.hdr = Some(Arc::new(file.hdr));
    Ok((img, first.filter(|p| !p.exists()).unwrap_or_else(|| path.into())))
}

pub fn to_sdr(gpu: &Gpu, (w, h): (u32, u32), hdr: &Hdr) -> Result<Image> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: hdr.data.as_ptr().cast(), SysMemPitch: w * 8, SysMemSlicePitch: 0 };
    let mut tex = None;
    unsafe { gpu.d3d.CreateTexture2D(&desc, Some(&data), Some(&mut tex))? };
    let view = srv(&gpu.d3d, &tex.unwrap())?;
    gpu.to_sdr(Source { view: &view, x: 0, y: 0, w, h, white: Some(hdr.white) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats() {
        for (v, h) in [(0.0, 0), (1.0, 0x3c00), (-2.0, 0xc000), (65504.0, 0x7bff), (1e9, 0x7bff), (5.960_464_5e-8, 1)] {
            assert_eq!(to_half(v), h, "{v}");
        }
        for h in (0..HALF_INFINITY).chain(0x8001..0x8000 | HALF_INFINITY) {
            assert_eq!(to_half(from_half(h)), h);
        }
        assert_eq!(from_half(0x7e00), 0.0);
    }

    #[test]
    fn pq_matches_the_standard() {
        for (nits, signal) in [(0.0, 0.0), (100.0, 0.508078), (1000.0, 0.751827), (10000.0, 1.0)] {
            assert!((pq(nits) - signal).abs() < 1e-5, "{nits} nits became {}", pq(nits));
            assert!((pq_to_nits(signal) - nits).abs() <= nits * 1e-3);
        }
    }

    #[test]
    fn content_needs_more_than_sdr() {
        let px = |c: [f32; 3]| [to_half(c[0]), to_half(c[1]), to_half(c[2]), 0];
        let fits = [px([3.0; 3]), px([0.0; 3]), px([3.01, 0.5, 0.0]), [0x7e00; 4]].concat();
        assert!(!has_content(&fits, 3.0));
        // Red and green of Display P3.
        assert!(!has_content(&[px([3.675, -0.126, -0.059]), px([-0.675, 3.126, -0.236])].concat(), 3.0));
        assert!(has_content(&[&fits[..], &px([3.1; 3])].concat(), 3.0));
        assert!(has_content(&[&fits[..], &px([0.1, 4.0, 0.1])].concat(), 3.0));
    }

    /// The SDR version of a gray picture whose brightness, relative to white, depends on the position.
    fn converted(gpu: &Gpu, (w, h): (u32, u32), brightness: impl Fn(f32, f32) -> f32) -> impl Fn(u32, u32) -> i32 {
        let white = 2.5;
        let data = (0..w * h).flat_map(|i| {
            let v = to_half(brightness((i % w) as f32, (i / w) as f32) * white);
            [v, v, v, 0]
        });
        let img = to_sdr(gpu, (w, h), &Hdr { white, data: data.collect() }).unwrap();
        move |x, y| img.pixel(x, y)[0] as i32
    }

    #[test]
    fn highlights_have_no_halo() {
        let gpu = Gpu::new().unwrap();
        let size = (800, 400);
        let from_centre = |x: f32, y: f32| ((x - 400.0).powi(2) + (y - 200.0).powi(2)).sqrt();

        // A hard edge separates a lamp from the wall behind it.
        let wall = 0.853;
        let lamp = converted(&gpu, size, |x, y| if from_centre(x, y) < 60.0 { 5.0 } else { wall });
        assert!(lamp(400, 200) > lamp(500, 200));
        for x in 462..800 {
            assert_eq!(lamp(x, 200), lamp(799, 0), "ring around the lamp at {x}");
        }

        // A glow fades into the wall. There the brightness may rise again, but too slowly to see.
        let glow = converted(&gpu, size, |x, y| wall + 5.0 * (-(from_centre(x, y) - 30.0).max(0.0) / 30.0).exp());
        for x in 400..760 {
            assert!(glow(x + 40, 200) <= glow(x, 200) + 2, "ring around the glow at {x}");
        }

        // An SDR page next to a video that is about as bright.
        let gray = srgb_to_linear(243.0 / 255.0);
        let video = |x: f32, y: f32| 1.1 + 0.6 * (x / 40.0).sin() * (y / 30.0).cos();
        let page = converted(&gpu, size, |x, y| if x < 400.0 { video(x, y) } else if x < 600.0 { gray } else { 1.0 });
        for y in (0..400).step_by(7) {
            assert!((page(404, y) - 243).abs() <= 12, "page is {} at the video", page(404, y));
            assert_eq!((page(440, y), page(590, y), page(610, y)), (243, 243, 255));
        }
    }

    /// Steps from black to 1000 nits, a colour outside sRGB and a transparent column.
    fn picture(white: f32) -> Image {
        let (w, h) = (64u32, 9u32);
        let mut img = Image::new(w, h);
        let mut data = Vec::new();
        for i in 0..w * h {
            let v = 12.5 * (i % w) as f32 / (w - 1) as f32;
            let c = if i / w == 8 { [v, -v * 0.05, v * 0.5] } else { [v, v * 0.5, v * 0.25] };
            data.extend([to_half(c[0]), to_half(c[1]), to_half(c[2]), 0]);
            img.data[i as usize * 4 + 3] = if i % w == 63 { 0 } else { 255 };
        }
        img.hdr = Some(Arc::new(Hdr { white, data }));
        img
    }

    fn assert_same_light(got: &Image, want: &Image) {
        let (a, b) = (got.hdr.as_ref().unwrap(), want.hdr.as_ref().unwrap());
        assert!((a.white - b.white).abs() < 1e-4);
        for (i, (p, q)) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)).enumerate() {
            let visible = want.data[i * 4 + 3] != 0;
            for c in 0..3 {
                let (p, q) = (from_half(p[c]), if visible { from_half(q[c]) } else { 0.0 });
                assert!((p - q).abs() <= 0.004 + 0.012 * q.abs().max(p.abs()) + q.abs() * 0.01, "pixel {i}: {p} instead of {q}");
            }
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mellowcap-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn com() {
        use windows::Win32::System::Com::*;
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    #[test]
    fn files_open_as_a_pair() {
        com();
        let gpu = Gpu::new().unwrap();
        let dir = folder("pair");
        let (first, second) = (dir.join("a.png"), dir.join("a HDR.png"));
        let mut img = picture(3.0);
        img.data[0..4].copy_from_slice(&[1, 2, 3, 255]);
        save(&img, &first, true).unwrap();
        for path in [&first, &second] {
            let (got, name) = open(&gpu, path).unwrap();
            assert_eq!(name, first);
            assert_eq!(got.pixel(0, 0), [1, 2, 3, 255]);
            assert_same_light(&got, &img);
        }
        // Alone, the HDR file still gives a usable picture.
        std::fs::remove_file(&first).unwrap();
        let (got, name) = open(&gpu, &second).unwrap();
        assert_eq!(name, first);
        assert_eq!((got.pixel(0, 0)[3], got.pixel(63, 0)), (255, [0, 0, 0, 0]));
        assert!(got.pixel(62, 0)[2] > 240 && got.pixel(10, 0)[2] < got.pixel(20, 0)[2]);
        assert_same_light(&got, &img);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unrelated_files_are_left_alone() {
        com();
        let gpu = Gpu::new().unwrap();
        let dir = folder("unrelated");
        let (first, second) = (dir.join("a.png"), dir.join("a HDR.png"));
        std::fs::write(&second, "mine").unwrap();
        save(&picture(3.0), &first, false).unwrap();
        assert_eq!(std::fs::read(&second).unwrap(), b"mine");
        assert!(dir.join("a HDR (1).png").exists());
        // Another program changed the SDR file later: the HDR file no longer shows the same.
        save(&picture(3.0), &first, true).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options().write(true).open(&second).unwrap().set_modified(old).unwrap();
        assert!(open(&gpu, &first).unwrap().0.hdr.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn crop_keeps_both_sides_aligned() {
        let img = picture(3.0);
        let part = img.crop(5, 2, 10, 4);
        let (a, b) = (part.hdr.unwrap(), img.hdr.unwrap());
        assert_eq!(a.data.len(), 160);
        assert_eq!(a.data[(3 * 10 + 9) * 4..], b.data[(5 * 64 + 14) * 4..][..4]);
    }
}
