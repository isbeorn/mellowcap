//! The HDR side of a picture: its original brightness next to the 8-bit version, and the PNG
//! files that hold it.

use crate::capture;
use crate::deflate::idat;
use crate::gpu::{Gpu, Samples, Source, srv};
use crate::image::{Image, Picture, rows};
use crate::settings;
use crate::ui::srgb_to_linear;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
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
    /// Empty for pictures that only get saved: those have `parts`.
    pub data: Vec<u16>,
    /// Regions with the samples for the file, by their top left corner. The rest of the picture
    /// is as bright as the 8-bit version.
    pub parts: Vec<(u32, u32, Arc<Samples>)>,
}

impl Hdr {
    pub fn new(white: f32, data: Vec<u16>) -> Self {
        Self { white, data, parts: Vec::new() }
    }

    /// The same regions in a picture that has a border of `n` pixels.
    pub fn moved(&self, n: u32) -> Self {
        let parts = self.parts.iter().map(|(x, y, s)| (x + n, y + n, s.clone())).collect();
        Self { white: self.white, data: Vec::new(), parts }
    }

    /// Whether there is anything that the 8-bit version cannot show.
    pub fn needed(&self) -> bool {
        self.parts.is_empty() || self.parts.iter().any(|p| p.2.bright())
    }
}

/// scRGB value of SDR white for files that don't tell: that of the HDR monitor, where most of
/// them come from, or else 203 nits as in ITU-R BT.2408.
pub fn usual_white() -> f32 {
    let monitors = capture::monitors().unwrap_or_default();
    monitors.iter().find(|m| m.hdr).map_or(203.0 / 80.0, |m| m.white)
}

const WHITE_KEY: &str = "SDR white (cd/m2)";

/// Start of a box at the end of our HDR videos that holds the scRGB value of SDR white. Other
/// programs skip boxes they don't know.
const WHITE_BOX: [u8; 24] = *b"\0\0\0\x1cuuidMellowcap: white";

pub fn write_white(video: &Path, white: f32) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::File::options().append(true).open(video)?.write_all(&[&WHITE_BOX[..], &white.to_be_bytes()].concat())
}

pub fn read_white(video: &Path) -> Option<f32> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(video).ok()?;
    file.seek(SeekFrom::End(-28)).ok()?;
    let mut end = [0; 28];
    file.read_exact(&mut end).ok()?;
    let white = f32::from_be_bytes([end[24], end[25], end[26], end[27]]);
    (end[..24] == WHITE_BOX && (0.5..=20.0).contains(&white)).then_some(white)
}

/// scRGB value of SDR white when a video was recorded.
pub fn white_of(video: &Path) -> f32 {
    read_white(video).unwrap_or_else(usual_white)
}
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

/// Half float bits above which a pixel is brighter than SDR can show, in all channels and in one.
/// Colours that are only more saturated than sRGB, such as Display P3 ones, exceed white in one
/// channel by up to 23 % and do not count.
pub fn limits(white: f32) -> [u16; 2] {
    // The tolerance of 1 % covers the rounding of half floats.
    [to_half(white * 1.01), to_half(white * 1.25)]
}

/// Whether any pixel is brighter than SDR can show.
pub fn has_content(data: &[u16], white: f32) -> bool {
    let [all, one] = limits(white);
    // Positive half floats order like integers.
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
    let mut out = vec![0; img.data.len()];
    fill_from_sdr(&mut out, img.stride(), &img.data, img.stride(), img.size(), white);
    out
}

/// The same for a region of `size`. `out` and `img` start at its first pixel and have `to` and
/// `from` values per row.
pub fn fill_from_sdr(out: &mut [u16], to: usize, img: &[u8], from: usize, (w, h): (u32, u32), white: f32) {
    let table: [u16; 256] = std::array::from_fn(|i| to_half(srgb_to_linear(i as f32 / 255.0) * white));
    let row = w as usize * 4;
    rows(&mut out[..(h as usize - 1) * to + row], to, |y, out| {
        for (o, p) in out[..row].as_chunks_mut().0.iter_mut().zip(img[y * from..][..row].as_chunks::<4>().0) {
            *o = [table[p[2] as usize], table[p[1] as usize], table[p[0] as usize], 0];
        }
    });
}

/// Samples of the PNG file by the half float bits of the brightness in nits. They have 12 bits,
/// more than eyes can tell apart.
pub fn samples() -> &'static [u16] {
    static SAMPLES: OnceLock<Vec<u16>> = OnceLock::new();
    SAMPLES.get_or_init(|| {
        (0..HALF_INFINITY).map(|h| ((pq(from_half(h)) * 65535.0 / 16.0).round() as u16).min(4095)).collect()
    })
}

/// Converts scRGB colours to pixels with three samples, which take the upper 12 bits of 16, high
/// byte first. The shader `cs_samples` gives the same ones.
fn convert(out: &mut [u8], light: impl Iterator<Item = [f32; 3]>) {
    let samples = samples();
    for (o, c) in out.as_chunks_mut::<6>().0.iter_mut().zip(light) {
        for (o, v) in o.as_chunks_mut().0.iter_mut().zip(bt709_to_bt2020(c)) {
            *o = (samples[to_half(v.max(0.0) * 80.0) as usize] << 4).to_be_bytes();
        }
    }
}

/// Converts a row of half floats.
pub fn convert_light(row: &[u16], out: &mut [u8]) {
    let mut done = 0;
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("f16c") {
        done = unsafe { wide::convert_light(row.as_chunks().0, out) };
    }
    let rest = row[done * 4..].as_chunks::<4>().0;
    convert(&mut out[done * 6..], rest.iter().map(|p| [from_half(p[0]), from_half(p[1]), from_half(p[2])]));
}

/// Converts a row of 8-bit pixels. `light` has the scRGB value of each of their levels.
pub fn convert_sdr(row: &[u8], light: &[f32; 256], out: &mut [u8]) {
    let row = row.as_chunks::<4>().0;
    let mut done = 0;
    if is_x86_feature_detected!("avx2") {
        done = unsafe { wide::convert_sdr(row, light, out) };
    }
    convert(&mut out[done * 6..], row[done..].iter().map(|p| [2, 1, 0].map(|i| light[p[i] as usize])));
}

/// The same with vector instructions. Both functions return how many pixels they converted.
mod wide {
    use super::{HALF_INFINITY, samples};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2,f16c")]
    pub fn convert_light(row: &[[u16; 4]], out: &mut [u8]) -> usize {
        // Without alpha, which does not matter and must not prevent equal pixels from being found.
        let colours = _mm256_set1_epi64x(0xffff_ffff_ffff);
        let load = |p: &[[u16; 4]; 4]| unsafe { _mm256_and_si256(_mm256_loadu_si256(p.as_ptr().cast()), colours) };
        convert(row, out, load, |p| {
            let light = |p| {
                let c = _mm256_cvtph_ps(p);
                // `from_half` has neither infinity nor NaN.
                let c = _mm256_and_ps(c, _mm256_cmp_ps::<_CMP_ORD_Q>(c, c));
                _mm256_max_ps(_mm256_min_ps(c, _mm256_set1_ps(65536.0)), _mm256_set1_ps(-65536.0))
            };
            (light(_mm256_castsi256_si128(p)), light(_mm256_extracti128_si256::<1>(p)))
        })
    }

    #[target_feature(enable = "avx2")]
    pub fn convert_sdr(row: &[[u8; 4]], light: &[f32; 256], out: &mut [u8]) -> usize {
        let load = |p: &[[u8; 4]; 4]| unsafe { _mm_loadu_si128(p.as_ptr().cast()) };
        convert(row, out, |p| _mm256_castsi128_si256(load(p)), |p| {
            let mut c = [0u8; 16];
            unsafe { _mm_storeu_si128(c.as_mut_ptr().cast(), _mm256_castsi256_si128(p)) };
            let at = |i: usize| light[c[i] as usize];
            (
                _mm256_setr_ps(at(2), at(1), at(0), 0.0, at(6), at(5), at(4), 0.0),
                _mm256_setr_ps(at(10), at(9), at(8), 0.0, at(14), at(13), at(12), 0.0),
            )
        })
    }

    /// `load` reads four pixels and `light` turns them into scRGB.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn convert<T>(
        row: &[[T; 4]],
        out: &mut [u8],
        load: impl Fn(&[[T; 4]; 4]) -> __m256i,
        light: impl Fn(__m256i) -> (__m256, __m256),
    ) -> usize {
        let samples: &[u16; HALF_INFINITY as usize] = samples().try_into().expect("all samples");
        let column = |a, b, c| _mm256_setr_ps(a, b, c, 0.0, a, b, c, 0.0);
        let (red, green, blue) =
            (column(0.627404, 0.069097, 0.016391), column(0.329283, 0.919540, 0.088013), column(0.043313, 0.011362, 0.895595));
        // Half float bits of the brightness in nits.
        let brightness = |c: __m256| {
            // Added in the same order as in `bt709_to_bt2020`, so that the rounding is the same.
            let r = _mm256_mul_ps(_mm256_permute_ps::<0b00_00_00_00>(c), red);
            let g = _mm256_mul_ps(_mm256_permute_ps::<0b01_01_01_01>(c), green);
            let b = _mm256_mul_ps(_mm256_permute_ps::<0b10_10_10_10>(c), blue);
            let light = _mm256_max_ps(_mm256_add_ps(_mm256_add_ps(r, g), b), _mm256_setzero_ps());
            // From here on like `to_half`.
            let nits = _mm256_min_ps(_mm256_mul_ps(light, _mm256_set1_ps(80.0)), _mm256_set1_ps(65504.0));
            let bits = _mm256_castps_si256(_mm256_mul_ps(nits, _mm256_set1_ps(f32::from_bits(0x0780_0000))));
            let odd = _mm256_and_si256(_mm256_srli_epi32::<13>(bits), _mm256_set1_epi32(1));
            _mm256_srli_epi32::<13>(_mm256_add_epi32(_mm256_add_epi32(bits, _mm256_set1_epi32(0xfff)), odd))
        };
        let (row, out) = (row.as_chunks::<4>().0, out.as_chunks_mut::<24>().0);
        // The previous pixels. Flat areas, the largest part of most screens, only repeat them.
        let mut before = _mm256_setzero_si256();
        let mut last = [0; 24];
        for (p, o) in row.iter().zip(&mut *out) {
            let p = load(p);
            if _mm256_movemask_epi8(_mm256_cmpeq_epi64(p, before)) != -1 {
                before = p;
                let (a, b) = light(p);
                let mut at = [[0u16; 4]; 4];
                // The two halves of both vectors take turns in the result.
                let all = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(brightness(a), brightness(b)));
                unsafe { _mm256_storeu_si256(at.as_mut_ptr().cast(), all) };
                for (at, o) in at.iter().zip(last.as_chunks_mut::<6>().0) {
                    for j in 0..3 {
                        // Always below infinity, which the compiler cannot know.
                        let sample = samples[(at[j] as usize).min(samples.len() - 1)] << 4;
                        [o[j * 2], o[j * 2 + 1]] = sample.to_be_bytes();
                    }
                }
            }
            *o = last;
        }
        row.len().min(out.len()) * 4
    }
}

/// Brings the samples of the graphics card, see `Samples`, into the order of the file.
pub fn unpack(high: &[u8], low: &[u8], out: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, rest) = out.as_chunks_mut::<32>();
    let whole = blocks.len();
    for ((o, high), low) in blocks.iter_mut().zip(high.as_chunks::<16>().0).zip(low.as_chunks::<8>().0) {
        // SSE2 is part of x86-64.
        unsafe {
            let high = _mm_loadu_si128(high.as_ptr().cast());
            let low = _mm_loadl_epi64(low.as_ptr().cast());
            let upper = _mm_set1_epi8(0xf0u8 as i8);
            let low = _mm_unpacklo_epi8(_mm_and_si128(low, upper), _mm_and_si128(_mm_slli_epi16(low, 4), upper));
            _mm_storeu_si128(o.as_mut_ptr().cast(), _mm_unpacklo_epi8(high, low));
            _mm_storeu_si128(o.as_mut_ptr().add(16).cast(), _mm_unpackhi_epi8(high, low));
        }
    }
    for (i, o) in rest.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let low = low[whole * 8 + i / 2];
        *o = [high[whole * 16 + i], if i % 2 == 0 { low & 0xf0 } else { low << 4 }];
    }
}

pub fn brightest_of(row: &[u8]) -> u16 {
    row.as_chunks().0.iter().fold(0, |most, p| most.max(u16::from_be_bytes(*p)))
}

/// A 16-bit PNG in BT.2020 PQ with absolute brightness. The samples have 12 significant bits
/// because the zeros below make the file a third smaller.
pub fn to_png(img: &dyn Picture, hdr: &Hdr) -> Vec<u8> {
    let opaque = img.is_opaque();
    let channels = if opaque { 3 } else { 4 };
    let size = img.size();
    let (w, h) = (size.0 as usize, size.1 as usize);
    let sdr: [f32; 256] = std::array::from_fn(|i| from_half(to_half(srgb_to_linear(i as f32 / 255.0) * hdr.white)));
    let parts: Vec<_> = hdr.parts.iter().filter(|p| p.2.bright()).collect();
    let brightest = AtomicU16::new(0);
    let data = idat(h, w * channels * 2, channels * 2, |y, out| {
        // The colours come first, at the end of the row if it also has transparency.
        let colours = &mut out[w * (channels - 3) * 2..];
        let part = |p: &&&(u32, u32, Arc<Samples>)| (p.1..p.1 + p.2.size.1).contains(&(y as u32));
        if !hdr.data.is_empty() {
            convert_light(&hdr.data[y * w * 4..][..w * 4], colours);
        } else {
            if parts.iter().filter(part).map(|p| p.2.size.0 as usize).sum::<usize>() < w {
                convert_sdr(&img.row(y), &sdr, colours);
            }
            for (x, top, samples) in parts.iter().filter(part) {
                if let Some((high, low)) = samples.row(y - *top as usize) {
                    unpack(high, low, &mut colours[*x as usize * 6..][..samples.size.0 as usize * 6]);
                }
            }
        }
        let mut most = 0;
        if opaque {
            most = brightest_of(out);
        } else {
            for (x, sdr) in img.row(y).as_chunks::<4>().0.iter().enumerate() {
                let mut p = [0; 8];
                // Nothing may stay behind in transparent areas.
                if sdr[3] != 0 {
                    p[..6].copy_from_slice(&out[w * 2 + x * 6..][..6]);
                    p[6..].fill(sdr[3]);
                    (0..3).for_each(|i| most = most.max(u16::from_be_bytes([p[i * 2], p[i * 2 + 1]])));
                }
                out[x * 8..][..8].copy_from_slice(&p);
            }
        }
        brightest.fetch_max(most, Relaxed);
    });
    let peak = pq_to_nits(brightest.into_inner() as f32 / 65535.0);

    let mut out = Vec::with_capacity(data.len() + 1024);
    let mut enc = png::Encoder::new(&mut out, size.0, size.1);
    enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    enc.set_depth(png::BitDepth::Sixteen);
    enc.add_text_chunk(WHITE_KEY.into(), (hdr.white * 80.0).to_string()).expect("PNG text");
    let mut writer = enc.write_header().expect("PNG header");
    writer.write_chunk(png::chunk::cICP, &CICP).expect("PNG colours");
    // Lets viewers fit the picture to their display. The average brightness is 0 for unknown.
    let light = [((peak * 10000.0) as u32).to_be_bytes(), [0; 4]].concat();
    writer.write_chunk(png::chunk::cLLI, &light).expect("PNG light level");
    writer.write_chunk(png::chunk::IDAT, &data).expect("PNG data");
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
    Some(Loaded { size, hdr: Hdr::new(white.unwrap_or_else(usual_white), data), alpha })
}

/// Where the HDR version of a saved picture goes.
fn sibling(path: &Path) -> PathBuf {
    path.with_file_name(format!("{} HDR.png", path.file_stem().unwrap_or_default().to_string_lossy()))
}

/// Saves the picture and next to it the HDR version if there is one. `ours` tells that both
/// files belong to this picture and may be replaced.
pub fn save(img: &Image, path: &Path, ours: bool) -> Result<()> {
    let Some(hdr) = &img.hdr else { return img.save(path) };
    if !hdr.needed() {
        return img.save(path);
    }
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

/// Saves a new screenshot whose SDR version is `png` already.
pub fn save_new(img: &dyn Picture, png: &[u8], path: &Path) -> Result<()> {
    let Some(hdr) = img.hdr().filter(|h| h.needed()) else {
        return std::fs::write(path, png).map_err(Into::into);
    };
    std::thread::scope(|s| {
        let first = s.spawn(|| std::fs::write(path, png));
        let second = to_png(img, hdr);
        first.join().expect("SDR file")?;
        std::fs::write(sibling(path), second).map_err(Into::into)
    })
}

/// Whether two files were written at about the same time. Otherwise another program may have
/// changed one of them.
fn saved_together(a: &Path, b: &Path) -> bool {
    let time = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified());
    let (Ok(a), Ok(b)) = (time(a), time(b)) else { return false };
    a.duration_since(b).unwrap_or_else(|e| e.duration()) < Duration::from_secs(10)
}

/// The existing files of a picture that was opened from or saved to `path`.
pub fn files_of(path: &Path) -> Vec<PathBuf> {
    let second = sibling(path);
    // `open` gives the name of the SDR file even if only the other one is there.
    if !path.exists() {
        return if second.exists() { vec![second] } else { Vec::new() };
    }
    if saved_together(path, &second) { vec![path.into(), second] } else { vec![path.into()] }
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
    let sdr = gpu.to_sdr(Source { view: &view, x: 0, y: 0, w, h, white: Some(hdr.white) })?;
    gpu.read_bgra(&sdr, 0, 0, w, h)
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
        let img = to_sdr(gpu, (w, h), &Hdr::new(white, data.collect())).unwrap();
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
        img.hdr = Some(Arc::new(Hdr::new(white, data)));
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
        assert_eq!(files_of(&first), [first.clone(), second.clone()]);
        // Alone, the HDR file still gives a usable picture.
        std::fs::remove_file(&first).unwrap();
        assert_eq!(files_of(&first), [second.clone()]);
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
        assert_eq!(files_of(&first), [first]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every half float in every channel, next to random ones. The width leaves a rest for all
    /// steps of the vector instructions and of the shader.
    #[test]
    fn all_ways_give_the_same_samples() {
        let (w, h) = (1021usize, 200usize);
        let mut seed = 1u32;
        let data: Vec<[u16; 4]> = (0..w * h).map(|i| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let mut p = [(seed >> 16) as u16, (seed >> 8) as u16, (seed >> 12) as u16 & 0x47ff, 0x3c00];
            p[i / 65536 % 3] = i as u16;
            p
        }).collect();
        let gpu = Gpu::new().unwrap();
        for rows in [&data[..], &data[..w * 20 + 8]] {
            // The second time only the first pixels of a few rows.
            let (w, h) = if rows.len() == data.len() { (w, h) } else { (5, 20) };
            let light: Vec<u16> = rows.chunks(1021).take(h).flat_map(|r| r[..w].as_flattened()).copied().collect();
            let tex = gpu.texture(w as u32, h as u32, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D11_BIND_SHADER_RESOURCE).unwrap();
            unsafe { gpu.ctx.UpdateSubresource(&tex, 0, None, light.as_ptr().cast(), w as u32 * 8, 0) };
            let view = srv(&gpu.d3d, &tex).unwrap();
            let source = Source { view: &view, x: 0, y: 0, w: w as u32, h: h as u32, white: Some(2.5) };
            let samples = gpu.samples(source, 1.0).unwrap();
            assert_eq!(samples.bright(), has_content(&light, 2.5));
            for (y, row) in light.chunks_exact(w * 4).enumerate() {
                let (mut want, mut got) = (vec![0; w * 6], vec![0; w * 6]);
                convert(&mut want, row.as_chunks().0.iter().map(|p: &[u16; 4]| [p[0], p[1], p[2]].map(from_half)));
                convert_light(row, &mut got);
                assert!(got == want, "row {y} on the CPU");
                let (high, low) = samples.row(y).unwrap();
                unpack(high, low, &mut got);
                assert!(got == want, "row {y} on the graphics card");
            }
        }
        assert!(gpu.samples(Source { view: &srv(&gpu.d3d, &gpu.texture(1, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D11_BIND_SHADER_RESOURCE).unwrap()).unwrap(), x: 0, y: 0, w: 60000, h: 60000, white: None }, 1.0).is_err());
    }

    /// Regions from the graphics card look like the same picture made from half floats.
    #[test]
    fn regions_fit_into_the_picture() {
        let gpu = Gpu::new().unwrap();
        let mut img = picture(3.0);
        let (w, h) = img.size();
        img.data.as_chunks_mut::<4>().0.iter_mut().enumerate().for_each(|(i, p)| p[..3].fill(i as u8));
        let light = img.hdr.take().unwrap();
        let tex = gpu.texture(w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D11_BIND_SHADER_RESOURCE).unwrap();
        unsafe { gpu.ctx.UpdateSubresource(&tex, 0, None, light.data.as_ptr().cast(), w * 8, 0) };
        let view = srv(&gpu.d3d, &tex).unwrap();
        // The left column of the region is not divisible by eight, and there is SDR on three sides.
        let part = |x: u32, y: u32, w: u32, h: u32, white: f32| {
            let source = Source { view: &view, x: x as i32, y: y as i32, w, h, white: Some(white) };
            (x, y, Arc::new(gpu.samples(source, 1.0).unwrap()))
        };
        // Nothing in the second region is brighter than its white.
        let parts = vec![part(13, 2, 51, 7, 3.0), part(0, 0, 9, 1, 12.0)];
        let mut want = from_sdr(&img, 3.0);
        for i in (0..(w * h) as usize).filter(|i| i % 64 >= 13 && i / 64 >= 2) {
            want[i * 4..][..4].copy_from_slice(&light.data[i * 4..][..4]);
        }
        let shared = Hdr { white: 3.0, data: Vec::new(), parts };
        assert!(shared.needed());
        assert!(to_png(&img, &shared) == to_png(&img, &Hdr::new(3.0, want.clone())));
        img.data.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        assert!(to_png(&img, &shared) == to_png(&img, &Hdr::new(3.0, want)));
        assert!(!Hdr { parts: shared.parts[1..].to_vec(), ..shared }.needed());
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
