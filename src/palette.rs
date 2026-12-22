//! Reduces a picture to 256 colours for GIF. Flat areas, which make up most of a screen, keep
//! their colour. The quantiser built into Windows is off by up to 18 levels there.

use crate::image::Image;

/// Colours are counted with this many bits per channel, but every bin knows its average.
const BITS: u32 = 6;
const BINS: usize = 1 << (3 * BITS);

#[derive(Clone, Copy, Default)]
struct Bin {
    count: u32,
    sum: [u32; 3],
}

pub struct Indexed {
    /// Blue, green, red.
    pub palette: Vec<[u8; 3]>,
    /// One byte per pixel, without padding.
    pub pixels: Vec<u8>,
}

fn bin_of(c: [i32; 3]) -> usize {
    c.iter().fold(0, |n, v| n << BITS | (v >> (8 - BITS)) as usize)
}

/// Splits the colours into at most 256 groups of similar ones and returns their averages.
fn median_cut(img: &Image) -> Vec<[u8; 3]> {
    let mut bins = vec![Bin::default(); BINS];
    for p in img.data.chunks_exact(4) {
        let bin = &mut bins[bin_of([p[0] as i32, p[1] as i32, p[2] as i32])];
        bin.count += 1;
        for i in 0..3 {
            bin.sum[i] += p[i] as u32;
        }
    }
    bins.retain(|b| b.count > 0);
    let average = |b: &Bin, i: usize| b.sum[i] / b.count;

    struct Group {
        from: usize,
        to: usize,
        axis: usize,
        /// Size of the error that a split would reduce.
        score: u64,
    }
    let group = |bins: &[Bin], from: usize, to: usize| {
        let part = &bins[from..to];
        let extent = |i: usize| {
            let values = part.iter().map(|b| average(b, i));
            values.clone().max().unwrap_or(0) - values.min().unwrap_or(0)
        };
        let axis = (0..3).max_by_key(|i| extent(*i)).unwrap();
        let count: u64 = part.iter().map(|b| b.count as u64).sum();
        // Rare colours matter too: text and thin lines cover few pixels.
        Group { from, to, axis, score: (extent(axis) as u64).pow(2) * (count as f64).sqrt() as u64 }
    };
    let mut groups = vec![group(&bins, 0, bins.len())];
    while groups.len() < 256 {
        let Some(i) = (0..groups.len()).max_by_key(|i| groups[*i].score).filter(|i| groups[*i].score > 0) else {
            break;
        };
        let g = groups.swap_remove(i);
        let part = &mut bins[g.from..g.to];
        part.sort_unstable_by_key(|b| average(b, g.axis));
        let half = part.iter().map(|b| b.count as u64).sum::<u64>() / 2;
        let mut seen = 0;
        let cut = part.iter().position(|b| {
            seen += b.count as u64;
            seen > half
        });
        let middle = g.from + cut.unwrap_or(0).clamp(1, part.len() - 1);
        groups.push(group(&bins, g.from, middle));
        groups.push(group(&bins, middle, g.to));
    }
    let mean = |g: &Group| {
        let part = &bins[g.from..g.to];
        let count: u64 = part.iter().map(|b| b.count as u64).sum::<u64>().max(1);
        [0, 1, 2].map(|i| ((part.iter().map(|b| b.sum[i] as u64).sum::<u64>() + count / 2) / count) as u8)
    };
    groups.iter().map(mean).collect()
}

pub fn index(img: &Image) -> Indexed {
    let palette = median_cut(img);
    let (w, h) = (img.width as usize, img.height as usize);
    let mut nearest = vec![u16::MAX; BINS];
    let mut lookup = |c: [i32; 3]| {
        let slot = &mut nearest[bin_of(c)];
        if *slot == u16::MAX {
            let distance = |p: &[u8; 3]| (0..3).map(|i| (p[i] as i32 - c[i]).pow(2)).sum::<i32>();
            *slot = (0..palette.len()).min_by_key(|i| distance(&palette[*i])).unwrap_or(0) as u16;
        }
        *slot as u8
    };
    // Floyd-Steinberg, but errors too small to see are dropped so that flat areas stay flat.
    let mut errors = [vec![[0i32; 3]; w + 2], vec![[0i32; 3]; w + 2]];
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        let (now, next) = {
            let (a, b) = errors.split_at_mut(1);
            if y % 2 == 0 { (&mut a[0], &mut b[0]) } else { (&mut b[0], &mut a[0]) }
        };
        next.fill([0; 3]);
        for x in 0..w {
            let p = &img.data[(y * w + x) * 4..][..3];
            let c = [0, 1, 2].map(|i| (p[i] as i32 + now[x + 1][i] / 16).clamp(0, 255));
            let n = lookup(c);
            pixels.push(n);
            for i in 0..3 {
                let e = c[i] - palette[n as usize][i] as i32;
                if e.abs() > 4 {
                    now[x + 2][i] += e * 7;
                    next[x][i] += e * 3;
                    next[x + 1][i] += e * 5;
                    next[x + 2][i] += e;
                }
            }
        }
    }
    Indexed { palette, pixels }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u32, h: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Image {
        let mut img = Image::new(w, h);
        for (i, p) in img.data.chunks_exact_mut(4).enumerate() {
            let c = color(i as u32 % w, i as u32 / w);
            p.copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
        img
    }

    #[test]
    fn few_colours_stay_exact() {
        let color = |x: u32, y: u32| [(x / 8 * 17) as u8, (y / 8 * 30) as u8, 64];
        let img = picture(128, 64, color);
        let out = index(&img);
        for (i, n) in out.pixels.iter().enumerate() {
            assert_eq!(out.palette[*n as usize], color(i as u32 % 128, i as u32 / 128));
        }
    }

    #[test]
    fn gradients_stay_close() {
        let color = |x: u32, y: u32| [x as u8, y as u8, ((x + y) / 2) as u8];
        let out = index(&picture(256, 256, color));
        assert!(out.palette.len() <= 256);
        let mut total = 0u64;
        for (i, n) in out.pixels.iter().enumerate() {
            let (p, c) = (out.palette[*n as usize], color(i as u32 % 256, i as u32 / 256));
            total += (0..3).map(|k| p[k].abs_diff(c[k]) as u64).sum::<u64>();
        }
        let average = total as f64 / (out.pixels.len() * 3) as f64;
        assert!(average < 9.0, "average error {average}");
    }

    #[test]
    fn single_colour() {
        let out = index(&picture(5, 3, |_, _| [1, 2, 3]));
        assert_eq!((out.palette.as_slice(), out.pixels), (&[[1, 2, 3]][..], vec![0; 15]));
    }
}
