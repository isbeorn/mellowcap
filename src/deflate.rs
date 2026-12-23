//! Image data for PNG files, compressed on several threads. The `png` crate uses only one, which
//! takes seconds for a large HDR picture.

use flate2::{Compress, Compression, FlushCompress, Status};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Bytes per block. Small ones keep all threads busy to the end. Blocks don't share repeated
/// content, which costs less than 1 % at this size.
const BLOCK: usize = 1 << 17;
/// The next level takes about 1.5 times as long and saves 1 to 4 %.
const LEVEL: u32 = 5;
const ADLER: u32 = 65521;

/// Filters and compresses a picture with `row` bytes per row and `bpp` bytes per pixel. `fill`
/// writes a row of it, so that no copy of the whole picture is needed. The result is the
/// content of the IDAT chunk.
pub fn idat(height: usize, row: usize, bpp: usize, fill: impl Fn(usize, &mut [u8]) + Sync) -> Vec<u8> {
    let rows = BLOCK.div_ceil(row).min(height);
    let blocks = height.div_ceil(rows);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(32)).min(blocks);
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        // Starts with the row above the block, which the filters refer to.
        let mut raw = vec![0; (rows + 1) * row];
        loop {
            let i = next.fetch_add(1, Relaxed);
            if i >= blocks {
                return done;
            }
            let (first, last) = (i * rows, ((i + 1) * rows).min(height));
            for (y, out) in (first..=last).zip(raw.chunks_exact_mut(row)) {
                if y > 0 {
                    fill(y - 1, out);
                } else {
                    out.fill(0);
                }
            }
            let data = filter(&raw[..(last - first + 1) * row], row, bpp);
            done.push((i, adler32(&data), data.len(), deflate(&data, i + 1 == blocks)));
        }
    };
    let mut parts: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        threads.into_iter().flat_map(|t| t.join().expect("PNG compression")).collect()
    });
    parts.sort_unstable_by_key(|p| p.0);

    let mut out = Vec::with_capacity(parts.iter().map(|p| p.3.len()).sum::<usize>() + 6);
    // Deflate with a window of 32 KB.
    out.extend([0x78, 0x9c]);
    let mut sum = 1;
    for (_, part_sum, len, data) in &parts {
        sum = combine(sum, *part_sum, *len);
        out.extend_from_slice(data);
    }
    out.extend(sum.to_be_bytes());
    out
}

/// All blocks but the last end at a whole byte and without the mark for the end of the data, so
/// that the next one can follow.
fn deflate(data: &[u8], last: bool) -> Vec<u8> {
    let mut encoder = Compress::new(Compression::new(LEVEL), false);
    // Has room for everything. `DeflateEncoder` flushes through a small buffer instead and can
    // lose the end of the data there.
    let mut out = Vec::with_capacity(data.len() + data.len() / 100 + 1024);
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        let rest = &data[encoder.total_in() as usize..];
        let status = encoder.compress_vec(rest, &mut out, flush).expect("PNG compression");
        let complete = if last { status == Status::StreamEnd } else { out.ends_with(&[0, 0, 255, 255]) };
        if complete && encoder.total_in() as usize == data.len() {
            return out;
        }
        out.reserve(data.len() / 10 + 1024);
    }
}

/// Filters all rows but the first with whatever leaves the smallest differences.
fn filter(raw: &[u8], row: usize, bpp: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / row);
    let mut line = vec![0; row];
    let mut best = vec![0; row];
    for y in 1..raw.len() / row {
        let (above, current) = raw[(y - 1) * row..(y + 1) * row].split_at(row);
        let mut smallest = (u64::MAX, 0);
        for kind in 0..5 {
            apply(kind, current, above, bpp, &mut line);
            let size = |v: &u8| (*v as i8).unsigned_abs() as u64;
            // The lower bytes of 16-bit samples are mostly noise and would only distract.
            let sum = if bpp > 4 { line.iter().step_by(2).map(size).sum() } else { line.iter().map(size).sum() };
            if sum < smallest.0 {
                smallest = (sum, kind);
                std::mem::swap(&mut line, &mut best);
            }
        }
        out.push(smallest.1);
        out.extend_from_slice(&best);
    }
    out
}

fn apply(kind: u8, current: &[u8], above: &[u8], bpp: usize, out: &mut [u8]) {
    // The first pixel has nothing to its left.
    let (first, rest) = out.split_at_mut(bpp);
    for (i, o) in first.iter_mut().enumerate() {
        *o = current[i].wrapping_sub(match kind {
            2 | 4 => above[i],
            3 => above[i] / 2,
            _ => 0,
        });
    }
    let n = rest.len();
    let (x, a) = (&current[bpp..], &current[..n]);
    let (b, c) = (&above[bpp..], &above[..n]);
    let mut each = |predict: fn(u8, u8, u8) -> u8| {
        for i in 0..n {
            rest[i] = x[i].wrapping_sub(predict(a[i], b[i], c[i]));
        }
    };
    match kind {
        0 => each(|_, _, _| 0),
        1 => each(|a, _, _| a),
        2 => each(|_, b, _| b),
        3 => each(|a, b, _| ((a as u16 + b as u16) / 2) as u8),
        _ => each(paeth),
    }
}

/// Whichever neighbour is closest to left + above - upper left.
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (x, y, z) = (a as i16, b as i16, c as i16);
    let (pa, pb, pc) = ((y - z).abs(), (x - z).abs(), (x + y - 2 * z).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1, 0);
    // As many bytes as fit before `b` can overflow.
    for part in data.chunks(5552) {
        for &v in part {
            a += v as u32;
            b += a;
        }
        a %= ADLER;
        b %= ADLER;
    }
    b << 16 | a
}

/// The checksum of two pieces from the checksums of both and the length of the second.
fn combine(first: u32, second: u32, len: usize) -> u32 {
    let base = ADLER as u64;
    let split = |v: u32| (v as u64 & 0xffff, v as u64 >> 16);
    let ((a1, b1), (a2, b2)) = (split(first), split(second));
    let len = len as u64 % base;
    let a = (a1 + a2 + base - 1) % base;
    let b = (len * a1 + b1 + b2 + base - len) % base;
    (b << 16 | a) as u32
}

#[test]
fn files_keep_every_pixel() {
    let mut seed = 1u32;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for (w, h) in [(1, 1), (3, 700), (1500, 900)] {
        for (color, depth, bpp) in [
            (png::ColorType::Rgb, png::BitDepth::Eight, 3),
            (png::ColorType::Rgba, png::BitDepth::Eight, 4),
            (png::ColorType::Rgb, png::BitDepth::Sixteen, 6),
            (png::ColorType::Rgba, png::BitDepth::Sixteen, 8),
        ] {
            // Flat areas, gradients and noise.
            let row = w * bpp;
            let raw: Vec<u8> = (0..row * h)
                .map(|i| match i / row * 4 / h {
                    0 => 200,
                    1 => (i % row / 7) as u8,
                    2 => (i / 11) as u8 ^ (random() & 3) as u8,
                    _ => random() as u8,
                })
                .collect();
            let mut file = Vec::new();
            let mut encoder = png::Encoder::new(&mut file, w as u32, h as u32);
            encoder.set_color(color);
            encoder.set_depth(depth);
            let mut writer = encoder.write_header().unwrap();
            let data = idat(h, row, bpp, |y, out| out.copy_from_slice(&raw[y * row..][..row]));
            writer.write_chunk(png::chunk::IDAT, &data).unwrap();
            writer.finish().unwrap();

            let mut reader = png::Decoder::new(std::io::Cursor::new(&file)).read_info().unwrap();
            let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
            reader.next_frame(&mut decoded).unwrap();
            assert!(decoded == raw, "{w}x{h} with {bpp} bytes per pixel changed");
        }
    }
}
