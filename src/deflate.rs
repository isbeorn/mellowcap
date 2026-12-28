//! Image data for PNG files, compressed on several threads. General purpose encoders spend most
//! of their time on searches that find nothing in filtered pictures.

use std::arch::x86_64::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread::Scope;

/// Bytes per part of the picture that one thread compresses on its own. Small ones keep all
/// threads busy to the end. Parts don't share repeated content, which costs less than 1 % at
/// this size.
const PART: usize = 1 << 17;
const ADLER: u32 = 65521;
/// Room behind the data for reads of whole vectors.
const PAD: usize = 32;

/// Filters and compresses a picture with `row` bytes per row and `bpp` bytes per pixel. `fill`
/// writes a row of it, so that no copy of the whole picture is needed. The result is the
/// content of the IDAT chunk.
pub fn idat(height: usize, row: usize, bpp: usize, fill: impl Fn(usize, &mut [u8]) + Sync) -> Vec<u8> {
    let rows = PART.div_ceil(row).min(height);
    let parts = height.div_ceil(rows);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(32)).min(parts);
    // Deflate with a window of 32 KB.
    let out = Some(vec![0x78, 0x9c]);
    let (ready, spare, used) = (Vec::new(), Vec::new(), Vec::new());
    let joined = Mutex::new(Joined { out, sum: 1, next: 0, len: 0, size: 0, ready, spare, used });
    let next = AtomicUsize::new(0);
    // Every other part first, which tells how large the result gets.
    let half = parts.div_ceil(2);
    let take = || {
        let n = next.fetch_add(1, Relaxed);
        (n < parts).then(|| if n < half { n * 2 } else { (n - half) * 2 + 1 })
    };
    let work = || {
        let mut present = take();
        // Threads that come too late need no memory.
        if present.is_none() {
            return;
        }
        let mut filter = Filter::new(row, bpp);
        let mut encoder = Encoder::new();
        let mut data = Vec::with_capacity(rows * (row + 1) + PAD);
        while let Some(i) = present {
            let (first, last) = (i * rows, ((i + 1) * rows).min(height));
            data.clear();
            filter.start(first, &fill);
            for y in first..last {
                filter.next(y, &fill, &mut data);
            }
            let len = data.len();
            let sum = simd_adler32::adler32(&data.as_slice());
            data.resize(len + PAD, 0);
            encoder.deflate(&data, len, i + 1 == parts, if bpp > 4 { 2 } else { 1 });
            let part = Part { i, data: std::mem::take(&mut encoder.out), sum, len };
            encoder.out = join(&joined, part, height * (row + 1));
            present = take();
        }
        joined.lock().unwrap().used.push((filter, encoder, data));
    };
    let needed = |i| i <= threads && next.load(Relaxed) < parts;
    std::thread::scope(|s| run(s, &work, 1, &needed));
    let joined = joined.into_inner().unwrap();
    let mut out = joined.out.unwrap();
    out.extend(joined.sum.to_be_bytes());
    if threads > 1 {
        // Giving the memory back takes as long as a fifth of the compression.
        _ = std::thread::Builder::new().spawn(|| drop((joined.used, joined.spare)));
    }
    out
}

struct Part {
    i: usize,
    /// Compressed.
    data: Vec<u8>,
    /// Checksum and length of the filtered data.
    sum: u32,
    len: usize,
}

/// The compressed parts in their order.
struct Joined {
    /// `None` while a thread appends to it.
    out: Option<Vec<u8>>,
    /// Checksum of the filtered data in it.
    sum: u32,
    /// The part that comes next.
    next: usize,
    /// Bytes of all finished parts before and after the compression.
    len: usize,
    size: usize,
    /// Parts that are not in `out` yet.
    ready: Vec<Part>,
    /// Memory of parts that are.
    spare: Vec<Vec<u8>>,
    /// Memory of threads that are done.
    used: Vec<(Filter, Encoder, Vec<u8>)>,
}

/// Hands over a part and returns memory for the next one. One thread at a time copies, and none
/// waits for it. `total` is the length of the whole filtered data.
fn join(joined: &Mutex<Joined>, part: Part, total: usize) -> Vec<u8> {
    let mut j = joined.lock().unwrap();
    j.len += part.len;
    j.size += part.data.len();
    j.ready.push(part);
    let begin = j.len * 2 >= total;
    if let Some(mut out) = j.out.take_if(|_| begin) {
        while let Some(at) = j.ready.iter().position(|p| p.i == j.next) {
            let part = j.ready.swap_remove(at);
            j.sum = combine(j.sum, part.sum, part.len);
            j.next += 1;
            let expected = (j.size as f64 / j.len as f64 * total as f64 * 1.05) as usize;
            drop(j);
            if out.capacity() - out.len() < part.data.len() {
                out.reserve_exact(part.data.len().max(expected.saturating_sub(out.len())) + 64);
            }
            out.extend_from_slice(&part.data);
            j = joined.lock().unwrap();
            j.spare.push(part.data);
        }
        j.out = Some(out);
    }
    j.spare.pop().unwrap_or_default()
}

/// Runs `work` on this thread, the one with number `i`, and on others as long as they are
/// `needed`. Each one starts two more, as one thread would take too long to start all.
fn run<'a, 'b>(
    scope: &'a Scope<'a, 'b>,
    work: &'a (impl Fn() + Sync),
    i: usize,
    needed: &'a (impl Fn(usize) -> bool + Sync),
) {
    for child in [i * 2, i * 2 + 1] {
        if needed(child) {
            // If that fails, the others do its part.
            _ = std::thread::Builder::new().spawn_scoped(scope, move || run(scope, work, child, needed));
        }
    }
    work();
}

/// Zeros left of a row, which stand for the pixel before the first one, and room for whole
/// vectors on the right.
const SIDE: usize = 16;

/// Filters rows one after the other.
struct Filter {
    bpp: usize,
    row: usize,
    /// The present row and the one above, between zeros.
    current: Vec<u8>,
    above: Vec<u8>,
}

impl Filter {
    fn new(row: usize, bpp: usize) -> Self {
        let zeros = || vec![0; SIDE + row + SIDE];
        Self { bpp, row, current: zeros(), above: zeros() }
    }

    /// Prepares for the rows from `first` on.
    fn start(&mut self, first: usize, fill: &impl Fn(usize, &mut [u8])) {
        let current = &mut self.current[SIDE..][..self.row];
        if first > 0 {
            fill(first - 1, current);
        } else {
            current.fill(0);
        }
    }

    /// Appends row `y` to `out`.
    fn next(&mut self, y: usize, fill: &impl Fn(usize, &mut [u8]), out: &mut Vec<u8>) {
        std::mem::swap(&mut self.current, &mut self.above);
        fill(y, &mut self.current[SIDE..][..self.row]);
        let kind = if self.current == self.above { 2 } else { self.best() };
        out.push(kind as u8);
        match kind {
            0 => out.extend_from_slice(&self.current[SIDE..][..self.row]),
            1 => self.write::<1>(out),
            2 => self.write::<2>(out),
            3 => self.write::<3>(out),
            _ => self.write::<4>(out),
        }
    }

    fn best(&self) -> usize {
        // 16-bit samples come from 12-bit values, where averages and Paeth add noise. Otherwise
        // averages are only worth it for noise.
        let deep = self.bpp > 4;
        // Repeats of a byte take nearly no space, whatever the byte is.
        let (changes, kind) = if deep { self.least::<0b111, false>() } else { self.least::<0b10111, false>() };
        if changes as usize * 2 <= self.row {
            return kind;
        }
        // Noise has no repeats, so the smallest values win.
        if deep { self.least::<0b111, true>().1 } else { self.least::<0b11111, true>().1 }
    }

    /// The filter out of `KINDS` with the smallest sum of values, or else with the fewest bytes
    /// that differ from the one before.
    fn least<const KINDS: u32, const SUMS: bool>(&self) -> (u64, usize) {
        unsafe {
            let zero = _mm_setzero_si128();
            let mut costs = [zero; 5];
            let mut before = [zero; 5];
            for start in (0..self.row).step_by(16 * 255) {
                let mut counts = [zero; 5];
                for i in (start..self.row.min(start + 16 * 255)).step_by(16) {
                    let mut count = |kind: usize| {
                        // Ends with a few values too many, which are small.
                        let v = self.filtered(kind, i);
                        counts[kind] = if SUMS {
                            _mm_add_epi64(counts[kind], _mm_sad_epu8(_mm_min_epu8(v, _mm_sub_epi8(zero, v)), zero))
                        } else {
                            let last = _mm_or_si128(_mm_slli_si128(v, 1), _mm_srli_si128(before[kind], 15));
                            before[kind] = v;
                            _mm_sub_epi8(counts[kind], _mm_cmpeq_epi8(v, last))
                        };
                    };
                    count(0);
                    count(1);
                    count(2);
                    if KINDS >> 3 & 1 > 0 {
                        count(3);
                    }
                    if KINDS >> 4 & 1 > 0 {
                        count(4);
                    }
                }
                for (cost, count) in costs.iter_mut().zip(counts) {
                    *cost = _mm_add_epi64(*cost, if SUMS { count } else { _mm_sad_epu8(count, zero) });
                }
            }
            let costs = costs.map(|c| (_mm_cvtsi128_si64(c) + _mm_cvtsi128_si64(_mm_srli_si128(c, 8))) as u64);
            let costs = if SUMS { costs } else { costs.map(|c| self.row.next_multiple_of(16) as u64 - c) };
            (0..5).filter(|k| KINDS >> k & 1 > 0).map(|k| (costs[k], k)).min().unwrap()
        }
    }

    fn write<const KIND: usize>(&self, out: &mut Vec<u8>) {
        out.reserve(self.row + SIDE);
        unsafe {
            let to = out.as_mut_ptr().add(out.len());
            for i in (0..self.row).step_by(16) {
                _mm_storeu_si128(to.add(i).cast(), self.filtered(KIND, i));
            }
            out.set_len(out.len() + self.row);
        }
    }

    /// 16 bytes of the present row after a filter, from byte `i` of the row on.
    #[inline(always)]
    unsafe fn filtered(&self, kind: usize, i: usize) -> __m128i {
        debug_assert!(i < self.row && self.bpp <= SIDE && self.current.len().min(self.above.len()) >= SIDE + i + 16);
        unsafe {
            let at = |row: &[u8], i: usize| _mm_loadu_si128(row.as_ptr().add(i).cast());
            let x = at(&self.current, SIDE + i);
            let left = || at(&self.current, SIDE + i - self.bpp);
            let above = || at(&self.above, SIDE + i);
            _mm_sub_epi8(
                x,
                match kind {
                    0 => _mm_setzero_si128(),
                    1 => left(),
                    2 => above(),
                    3 => {
                        // Rounds down, unlike the instruction.
                        let (a, b) = (left(), above());
                        let odd = _mm_and_si128(_mm_xor_si128(a, b), _mm_set1_epi8(1));
                        _mm_sub_epi8(_mm_avg_epu8(a, b), odd)
                    }
                    _ => {
                        // Whichever is closest to left + above - corner. That is the corner, unless
                        // it is at least twice as far from one of them as from the other.
                        let (a, b, corner) = (left(), above(), at(&self.above, SIDE + i - self.bpp));
                        let (low, high) = (_mm_min_epu8(a, b), _mm_max_epu8(a, b));
                        let (up, down) = (_mm_subs_epu8(corner, low), _mm_subs_epu8(high, corner));
                        let twice = |near, far| {
                            _mm_cmpeq_epi8(_mm_subs_epu8(_mm_adds_epu8(near, near), far), _mm_setzero_si128())
                        };
                        let pick = |mask, a, b| _mm_or_si128(_mm_and_si128(mask, a), _mm_andnot_si128(mask, b));
                        pick(twice(down, up), low, pick(twice(up, down), high, corner))
                    }
                },
            )
        }
    }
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

/// How hard the encoder looks for repeated content.
#[derive(Clone, Copy)]
struct Level {
    /// A repetition of this length is good enough.
    nice: usize,
    /// Tries whether a repetition that starts a byte later is longer, up to this length.
    lazy: usize,
    /// Places to remember at both ends of a repetition.
    edge: usize,
}

const DENSE: Level = Level { nice: 64, lazy: 32, edge: 6 };
/// For flat areas and text, where little else is to do.
const SPARSE: Level = Level { nice: 258, lazy: 64, edge: 32 };
/// Sequences and literals per step.
const FEW: usize = 1 << 10;

/// Bytes that go through the search at once. Then the level can change.
const STEP: usize = 1 << 14;
/// Literals and repetitions that are worth their own Huffman codes.
const TOKENS: usize = 12000;
const WINDOW: usize = 1 << 15;
/// Bytes that have to repeat for a place to be found by hash, and bits of the hash.
const START: u32 = 6;
const HASH: u32 = 13;
const WAYS: usize = 8;

/// Newest first.
#[derive(Clone, Copy)]
#[repr(align(16))]
struct Places([u16; WAYS]);

/// Literals followed by a repetition.
#[derive(Clone, Copy)]
struct Seq {
    literals: u32,
    len: u16,
    dist: u16,
}

const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_EXTRA: [u8; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// First values of the ranges that share a symbol.
const fn bases<const N: usize>(extra: [u8; N], first: u16) -> [u16; N] {
    let mut out = [first; N];
    let mut i = 1;
    while i < N {
        out[i] = out[i - 1] + (1 << extra[i - 1]);
        i += 1;
    }
    out
}

const LEN_BASE: [u16; 29] = {
    let mut out = bases(LEN_EXTRA, 3);
    // The longest one has a symbol of its own.
    out[28] = 258;
    out
};
const DIST_BASE: [u16; 30] = bases(DIST_EXTRA, 1);

/// Symbols of all lengths from 3.
static LEN_SYMBOL: [u8; 256] = {
    let mut out = [0; 256];
    let (mut i, mut s) = (0, 0);
    while i < 256 {
        if s < 28 && LEN_BASE[s + 1] as usize <= i + 3 {
            s += 1;
        }
        out[i] = s as u8;
        i += 1;
    }
    out
};

#[inline(always)]
fn dist_symbol(dist: usize) -> usize {
    // Two symbols for every power of two.
    let d = dist as u32 - 1;
    let bits = 31 - (d | 1).leading_zeros();
    if d < 2 { d as usize } else { (bits * 2 + (d >> (bits - 1) & 1)) as usize }
}

#[inline(always)]
fn load(data: &[u8], i: usize) -> u64 {
    debug_assert!(i + 8 <= data.len());
    unsafe { data.as_ptr().add(i).cast::<u64>().read_unaligned() }
}

/// Number of equal bytes at two places, at most `max`.
#[inline(always)]
fn common(data: &[u8], a: usize, b: usize, max: usize) -> usize {
    debug_assert!(a.max(b) + max + 16 <= data.len());
    let mut n = 0;
    while n < max {
        let differ = unsafe {
            let at = |i: usize| _mm_loadu_si128(data.as_ptr().add(i + n).cast());
            !_mm_movemask_epi8(_mm_cmpeq_epi8(at(a), at(b))) & 0xffff
        };
        if differ != 0 {
            return (n + differ.trailing_zeros() as usize).min(max);
        }
        n += 16;
    }
    max
}

/// Bits that the symbols of the previous block took, extra bits included.
struct Costs {
    /// Of literals, in 16ths.
    average: u32,
    len: [u8; 256],
    dist: [u8; 32],
}

impl Costs {
    /// Typical ones for filtered pictures.
    fn new() -> Self {
        let len = std::array::from_fn(|i| 6 + LEN_EXTRA[LEN_SYMBOL[i] as usize]);
        let dist = std::array::from_fn(|i| 5 + DIST_EXTRA.get(i).unwrap_or(&0));
        Self { average: 64, len, dist }
    }

    fn update(&mut self, literals: &[u8; 288], dists: &[u8; 32], symbols: &[u32; 288]) {
        let sum: u32 = symbols[..256].iter().zip(literals).map(|(n, b)| n * *b as u32).sum();
        self.average = sum * 16 / symbols[..256].iter().sum::<u32>().max(1);
        let or = |v: u8, unused: u8| if v == 0 { unused } else { v };
        for (c, s) in self.len.iter_mut().zip(LEN_SYMBOL) {
            *c = or(literals[257 + s as usize], 11) + LEN_EXTRA[s as usize];
        }
        for (i, extra) in DIST_EXTRA.iter().enumerate() {
            self.dist[i] = or(dists[i], 9) + extra;
        }
    }
}

struct Match {
    /// Bits that it saves.
    gain: i32,
    len: usize,
    dist: usize,
}

/// Writes deflate data.
struct Encoder {
    /// The latest places with the same start, by hash. All places are the lower 16 bits.
    places: Box<[Places; 1 << HASH]>,
    seqs: Vec<Seq>,
    /// How often the present block uses every symbol.
    symbols: [u32; 288],
    dists: [u32; 32],
    costs: Costs,
    out: Vec<u8>,
    /// Bits that are not in `out` yet.
    bits: u64,
    count: u32,
}

impl Encoder {
    fn new() -> Self {
        Self {
            places: vec![Places([0; WAYS]); 1 << HASH].try_into().unwrap_or_else(|_| unreachable!()),
            seqs: Vec::with_capacity(TOKENS),
            symbols: [0; 288],
            dists: [0; 32],
            costs: Costs::new(),
            out: Vec::new(),
            bits: 0,
            count: 0,
        }
    }

    /// Compresses `data` up to `end` into `out`. All blocks but the last end at a whole byte and
    /// without the mark for the end of the data, so that the next one can follow. `near` is a
    /// distance at which repetitions are likely.
    #[inline(always)]
    fn deflate(&mut self, data: &[u8], end: usize, last: bool, near: usize) {
        self.places.fill(Places([0; WAYS]));
        self.costs = Costs::new();
        self.out.clear();
        self.seqs.clear();
        let (mut start, mut p, mut literals, mut recent) = (0, 0, 0, 1);
        // Sequences and literals of the block, and bytes that need none.
        let (mut tokens, mut copied) = (0, 0);
        let mut level = SPARSE;
        while p < end {
            let before = self.seqs.len();
            p = self.search(data, p, end, &mut literals, &mut recent, near, level);
            copied += self.seqs[before..].iter().map(|s| s.len as usize - 1).sum::<usize>();
            // Can get fewer when a repetition takes over literals of the step before.
            let now = p - start - copied;
            level = if now < tokens + FEW { SPARSE } else { DENSE };
            tokens = now;
            if tokens >= TOKENS || p == end {
                self.block(data, start, p, last && p == end);
                self.seqs.clear();
                (start, literals, tokens, copied) = (p, 0, 0, 0);
            }
        }
        if !last {
            // An empty stored block.
            self.put(0, 3);
        }
        self.align();
        if !last {
            self.out.extend([0, 0, 255, 255]);
        }
    }

    /// Adds the sequences of one step and returns where it ended. `literals` are those after the
    /// last sequence.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn search(
        &mut self,
        data: &[u8],
        from: usize,
        end: usize,
        literals: &mut usize,
        recent: &mut usize,
        near: usize,
        level: Level,
    ) -> usize {
        let until = (from + STEP).min(end);
        let mut p = from;
        // Start of the literals that belong to no sequence yet.
        let mut open = from - *literals;
        if p == 0 {
            // Has nothing to refer to, but the checks below look back this far.
            while p < near.min(until) {
                self.insert(data, p);
                self.symbols[data[p] as usize] += 1;
                p += 1;
            }
        }
        while p < until {
            let word = load(data, p) as u32;
            let same = |dist: usize| load(data, p - dist) as u32 == word;
            let places = self.insert(data, p);
            if !(same(1) | same(near) | same((p as u16).wrapping_sub(places.0[0]) as usize)) {
                self.symbols[data[p] as usize] += 1;
                p += 1;
                // Looks less often within noise.
                let skip = ((p - open) / 128).min(15);
                for v in &data[p..(p + skip).min(until)] {
                    self.symbols[*v as usize] += 1;
                    p += 1;
                }
                continue;
            }
            if same(1) {
                // Repeats of the byte before are frequent and long.
                let mut n = common(data, p, p - 1, end - p);
                if n >= 8 {
                    while n >= 3 {
                        let len = if n > 258 && n < 261 { n - 3 } else { n.min(258) };
                        self.push(p - open, len, 1);
                        p += len;
                        n -= len;
                        open = p;
                    }
                    for q in p - 3..p {
                        self.insert(data, q);
                    }
                    continue;
                }
            }
            let mut found = self.find(data, p, end, &places, near, *recent, level);
            if found.len == 0 {
                self.symbols[data[p] as usize] += 1;
                p += 1;
                continue;
            }
            let mut known = p + 1;
            while found.len < level.lazy && p + 1 < end {
                let places = self.insert(data, p + 1);
                known += 1;
                // Nearly always, none of the places has more to offer.
                let tail = p + found.len - 2;
                let word = load(data, tail) as u32;
                let mut longer = false;
                for place in places.0 {
                    longer |= load(data, tail - (p as u16).wrapping_add(1).wrapping_sub(place) as usize) as u32 == word;
                }
                if !longer {
                    break;
                }
                let next = self.find(data, p + 1, end, &places, near, *recent, level);
                if next.gain <= found.gain {
                    break;
                }
                found = next;
                self.symbols[data[p] as usize] += 1;
                p += 1;
            }
            let after = p + found.len;
            while p > open && p > found.dist && data[p - 1] == data[p - 1 - found.dist] && found.len < 258 {
                p -= 1;
                found.len += 1;
                self.symbols[data[p] as usize] -= 1;
            }
            self.push(p - open, found.len, found.dist);
            *recent = found.dist;
            if found.len > level.edge * 2 {
                // The places at both ends are enough to find most repetitions of it.
                for i in 0..level.edge {
                    self.insert(data, p + 1 + i);
                }
                for i in after - level.edge..after {
                    self.insert(data, i);
                }
            } else {
                for q in known..after {
                    self.insert(data, q);
                }
            }
            p = after;
            open = p;
        }
        *literals = p - open;
        p
    }

    #[inline(always)]
    fn push(&mut self, literals: usize, len: usize, dist: usize) {
        self.seqs.push(Seq { literals: literals as u32, len: len as u16, dist: dist as u16 });
        self.symbols[257 + LEN_SYMBOL[len - 3] as usize] += 1;
        self.dists[dist_symbol(dist)] += 1;
    }

    /// Remembers a place and returns the ones before with the same hash.
    #[inline(always)]
    fn insert(&mut self, data: &[u8], p: usize) -> Places {
        let hash = ((load(data, p) << (64 - 8 * START)).wrapping_mul(0x9e37_79b1_85eb_ca87) >> (64 - HASH)) as usize;
        let places = &mut self.places[hash];
        let before = *places;
        unsafe {
            let all = _mm_load_si128(before.0.as_ptr().cast());
            _mm_store_si128(places.0.as_mut_ptr().cast(), _mm_insert_epi16(_mm_slli_si128(all, 2), p as i32, 0));
        }
        before
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn find(
        &mut self,
        data: &[u8],
        p: usize,
        end: usize,
        places: &Places,
        near: usize,
        recent: usize,
        level: Level,
    ) -> Match {
        let max = (end - p).min(258);
        // The length in the upper bits, then the nearest first.
        let mut best = 0;
        // Those with 16 equal bytes, which may go on.
        let mut long = 0u32;
        let mut dists = [0; WAYS + 2];
        dists[0] = near;
        dists[WAYS + 1] = recent;
        for i in 0..WAYS {
            // Never before the start of the data, but can be 0 or outside the window.
            dists[i + 1] = (p as u16).wrapping_sub(places.0[i]) as usize;
        }
        for (i, dist) in dists.into_iter().enumerate() {
            debug_assert!(dist <= p && p + 16 <= data.len());
            let len = unsafe {
                let at = |i: usize| _mm_loadu_si128(data.as_ptr().add(i).cast());
                let equal = _mm_movemask_epi8(_mm_cmpeq_epi8(at(p), at(p - dist))) as u32;
                (!equal).trailing_zeros()
            };
            let len = if dist.wrapping_sub(1) < WINDOW { len } else { 0 };
            best = best.max(len << 8 | (WAYS + 1 - i) as u32);
            long |= (len >> 4) << i;
        }
        let mut dist = dists[WAYS + 1 - (best & 0xff) as usize];
        let mut len = (best >> 8) as usize;
        if long != 0 {
            len = common(data, p, p - dist, max);
            long &= long - 1;
            // Has 16 bytes at least as long as it can grow.
            while long != 0 && len < level.nice.min(max) {
                let d = dists[long.trailing_zeros() as usize];
                long &= long - 1;
                if load(data, p + len - 7) == load(data, p + len - 7 - d) {
                    let l = common(data, p, p - d, max);
                    if l > len {
                        (len, dist) = (l, d);
                    }
                }
            }
        }
        let len = len.min(max);
        if len < 4 {
            return Match { gain: 0, len: 0, dist: 0 };
        }
        let literals = (len as i32 * self.costs.average as i32) >> 4;
        let gain = literals - self.costs.len[len - 3] as i32 - self.costs.dist[dist_symbol(dist)] as i32;
        if gain > 0 { Match { gain, len, dist } } else { Match { gain: 0, len: 0, dist: 0 } }
    }

    #[inline(always)]
    fn put(&mut self, value: u64, bits: u32) {
        self.bits |= value << self.count;
        self.count += bits;
    }

    /// Moves whole bytes to `out`, which must have room for 8. Leaves space for 56 bits.
    #[inline(always)]
    fn flush(&mut self) {
        debug_assert!(self.out.len() + 8 <= self.out.capacity() && self.count < 64);
        unsafe {
            self.out.as_mut_ptr().add(self.out.len()).cast::<u64>().write_unaligned(self.bits.to_le());
            self.out.set_len(self.out.len() + self.count as usize / 8);
        }
        self.bits >>= self.count & !7;
        self.count &= 7;
    }

    fn align(&mut self) {
        self.out.reserve(16);
        self.count = self.count.next_multiple_of(8);
        self.flush();
    }

    /// Writes the sequences for `data[start..end]`, as a block.
    #[inline(always)]
    fn block(&mut self, data: &[u8], start: usize, end: usize, last: bool) {
        let mut symbols = std::mem::replace(&mut self.symbols, [0; 288]);
        let dists = std::mem::take(&mut self.dists);
        symbols[256] = 1;
        // Some decoders want two distances at least.
        let mut used = dists;
        for i in 0..2 {
            if used.iter().filter(|v| **v > 0).count() < 2 {
                used[i] = used[i].max(1);
            }
        }
        let (mut symbol_bits, mut dist_bits) = ([0u8; 288], [0u8; 32]);
        // Four literals of 14 bits fit between two flushes.
        code_lengths(&symbols[..286], 14, &mut symbol_bits);
        code_lengths(&used[..30], 14, &mut dist_bits);
        self.costs.update(&symbol_bits, &dist_bits, &symbols);
        let header = Header::new(&symbol_bits, &dist_bits);

        let extra = symbols[257..].iter().zip(LEN_EXTRA).chain(dists.iter().zip(DIST_EXTRA));
        let extra = extra.map(|(n, e)| *n as usize * e as usize).sum::<usize>();
        let size = |symbol_bits: &[u8; 288], dist_bits: &[u8; 32]| {
            let bits = symbols.iter().zip(symbol_bits).chain(dists.iter().zip(dist_bits));
            3 + extra + bits.map(|(n, b)| *n as usize * *b as usize).sum::<usize>()
        };
        let dynamic = size(&symbol_bits, &dist_bits) + header.size;
        let mut fixed_bits = [8; 288];
        fixed_bits[144..256].fill(9);
        fixed_bits[256..280].fill(7);
        let fixed = size(&fixed_bits, &[5; 32]);
        let parts = (end - start).div_ceil(0xffff);
        if (end - start + parts * 5) * 8 < dynamic.min(fixed) {
            self.out.reserve(end - start + parts * 5 + 16);
            for (i, part) in data[start..end].chunks(0xffff).enumerate() {
                self.put((last && i + 1 == parts) as u64, 3);
                self.align();
                let len = part.len() as u16;
                self.out.extend(len.to_le_bytes());
                self.out.extend((!len).to_le_bytes());
                self.out.extend_from_slice(part);
            }
            return;
        }
        self.out.reserve(dynamic.min(fixed) / 8 + 64);
        if fixed <= dynamic {
            (symbol_bits, dist_bits) = (fixed_bits, [5; 32]);
            self.put(last as u64 | 1 << 1, 3);
        } else {
            self.put(last as u64 | 2 << 1, 3);
            header.write(self);
        }
        // Bits to add in the lower byte, the code above.
        let mut table = [0u32; 288];
        for ((t, code), bits) in table.iter_mut().zip(codes(&symbol_bits)).zip(symbol_bits) {
            *t = (code as u32) << 8 | bits as u32;
        }
        let dist_codes = codes(&dist_bits);
        let seqs = std::mem::take(&mut self.seqs);
        // Local, because the compiler can't keep fields in registers here.
        let (mut bits, mut count) = (self.bits, self.count);
        let mut to = unsafe { self.out.as_mut_ptr().add(self.out.len()) };
        let mut flush = |bits: &mut u64, count: &mut u32| unsafe {
            to.cast::<u64>().write_unaligned(*bits);
            to = to.add(*count as usize / 8);
            *bits >>= *count & !7;
            *count &= 7;
        };
        let mut literals = |part: &[u8], bits: &mut u64, count: &mut u32| {
            let (fours, rest) = part.as_chunks::<4>();
            for four in fours {
                for v in four {
                    let t = table[*v as usize];
                    *bits |= ((t >> 8) as u64) << *count;
                    *count += t & 0xff;
                }
                flush(bits, count);
            }
            for v in rest {
                let t = table[*v as usize];
                *bits |= ((t >> 8) as u64) << *count;
                *count += t & 0xff;
            }
            flush(bits, count);
        };
        let mut p = start;
        for s in &seqs {
            literals(&data[p..p + s.literals as usize], &mut bits, &mut count);
            p += s.literals as usize + s.len as usize;
            let mut put = |value: u32, n: u32| {
                bits |= (value as u64) << count;
                count += n;
            };
            let i = LEN_SYMBOL[s.len as usize - 3] as usize;
            let t = table[257 + i];
            put(t >> 8, t & 0xff);
            put((s.len - LEN_BASE[i]) as u32, LEN_EXTRA[i] as u32);
            let i = dist_symbol(s.dist as usize);
            put(dist_codes[i] as u32, dist_bits[i] as u32);
            put((s.dist - DIST_BASE[i]) as u32, DIST_EXTRA[i] as u32);
            // Leaves less than 56 bits free, which the next literals need.
            literals(&[], &mut bits, &mut count);
        }
        literals(&data[p..end], &mut bits, &mut count);
        self.seqs = seqs;
        unsafe { self.out.set_len(to.offset_from(self.out.as_ptr()) as usize) };
        debug_assert!(self.out.len() + 8 <= self.out.capacity());
        (self.bits, self.count) = (bits, count);
        self.put((table[256] >> 8) as u64, table[256] & 0xff);
        self.flush();
    }
}

/// The code lengths of a block, which are compressed themselves.
struct Header {
    symbols: usize,
    dists: usize,
    /// Symbol and extra bits.
    items: [(u8, u8); 316],
    len: usize,
    /// Code lengths of the items.
    bits: [u8; 19],
    listed: usize,
    size: usize,
}

const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

impl Header {
    fn new(symbol_bits: &[u8; 288], dist_bits: &[u8; 32]) -> Self {
        let used = |bits: &[u8]| bits.iter().rposition(|b| *b > 0).map_or(0, |i| i + 1);
        let (symbols, dists) = (used(symbol_bits), used(dist_bits));
        let mut all = [0u8; 316];
        all[..symbols].copy_from_slice(&symbol_bits[..symbols]);
        all[symbols..symbols + dists].copy_from_slice(&dist_bits[..dists]);
        let mut out = Self { symbols, dists, items: [(0, 0); 316], len: 0, bits: [0; 19], listed: 0, size: 14 };
        let mut counts = [0u32; 19];
        let mut push = |symbol: u8, extra: usize| {
            out.items[out.len] = (symbol, extra as u8);
            out.len += 1;
            counts[symbol as usize] += 1;
        };
        for run in all[..symbols + dists].chunk_by(|a, b| a == b) {
            let (value, mut n) = (run[0], run.len());
            if value == 0 {
                while n >= 11 {
                    push(18, n.min(138) - 11);
                    n -= n.min(138);
                }
                if n >= 3 {
                    push(17, n - 3);
                    n = 0;
                }
            } else {
                push(value, 0);
                n -= 1;
                while n >= 3 {
                    push(16, n.min(6) - 3);
                    n -= n.min(6);
                }
            }
            (0..n).for_each(|_| push(value, 0));
        }
        code_lengths(&counts, 7, &mut out.bits);
        out.listed = ORDER.iter().rposition(|i| out.bits[*i] > 0).map_or(4, |i| i.max(3) + 1);
        out.size += out.listed * 3;
        out.size += (0..19).map(|i| counts[i] as usize * (out.bits[i] + Self::extra(i as u8)) as usize).sum::<usize>();
        out
    }

    fn extra(symbol: u8) -> u8 {
        match symbol {
            16 => 2,
            17 => 3,
            18 => 7,
            _ => 0,
        }
    }

    fn write(&self, to: &mut Encoder) {
        to.out.reserve(self.size / 8 + 16);
        to.put((self.symbols as u64 - 257) | (self.dists as u64 - 1) << 5 | (self.listed as u64 - 4) << 10, 14);
        to.flush();
        for i in &ORDER[..self.listed] {
            to.put(self.bits[*i] as u64, 3);
            to.flush();
        }
        let codes = codes(&self.bits);
        for &(symbol, extra) in &self.items[..self.len] {
            to.put(codes[symbol as usize] as u64, self.bits[symbol as usize] as u32);
            to.put(extra as u64, Self::extra(symbol) as u32);
            to.flush();
        }
    }
}

/// Lengths of Huffman codes with at most `limit` bits.
fn code_lengths(counts: &[u32], limit: usize, out: &mut [u8]) {
    out.fill(0);
    let mut list = [0u64; 288];
    let mut n = 0;
    for (i, &count) in counts.iter().enumerate() {
        list[n] = (count as u64) << 16 | i as u64;
        n += (count > 0) as usize;
    }
    let list = &mut list[..n];
    if n < 2 {
        list.iter().for_each(|v| out[*v as u16 as usize] = 1);
        return;
    }
    list.sort_unstable();
    // After Moffat and Katajainen: counts become parents, then depths, all in one array.
    let mut a = [0u32; 288];
    a.iter_mut().zip(&*list).for_each(|(a, v)| *a = (v >> 16) as u32);
    let (mut root, mut leaf) = (0, 0);
    for next in 0..n - 1 {
        let mut take = |a: &mut [u32; 288]| {
            if leaf >= n || (root < next && a[root] < a[leaf]) {
                root += 1;
                std::mem::replace(&mut a[root - 1], next as u32)
            } else {
                leaf += 1;
                a[leaf - 1]
            }
        };
        let sum = take(&mut a) + take(&mut a);
        a[next] = sum;
    }
    a[n - 2] = 0;
    for i in (0..n - 2).rev() {
        a[i] = a[a[i] as usize] + 1;
    }
    // Leaves per depth from the inner nodes per depth.
    let mut leaves = [0u32; 32];
    let (mut i, mut slots, mut depth) = (n - 1, 1, 0);
    let mut left = n;
    while left > 0 {
        let mut inner = 0;
        while i > 0 && a[i - 1] == depth {
            inner += 1;
            i -= 1;
        }
        let here = slots - inner;
        leaves[(depth as usize).min(limit)] += here as u32;
        left -= here;
        slots = inner * 2;
        depth += 1;
    }
    // Codes that are too long take the place of a pair further up.
    let mut sum: u32 = (1..=limit).map(|l| leaves[l] << (limit - l)).sum();
    while sum > 1 << limit {
        let l = (1..limit).rev().find(|l| leaves[*l] > 0).unwrap();
        leaves[limit] -= 1;
        leaves[l] -= 1;
        leaves[l + 1] += 2;
        sum -= 1;
    }
    let mut from_rare = list.iter();
    for l in (1..=limit).rev() {
        for v in from_rare.by_ref().take(leaves[l] as usize) {
            out[*v as u16 as usize] = l as u8;
        }
    }
}

/// Codes with their bits in the order of the file.
fn codes<const N: usize>(bits: &[u8; N]) -> [u16; N] {
    let mut counts = [0u16; 16];
    bits.iter().for_each(|b| counts[*b as usize] += 1);
    counts[0] = 0;
    let mut next = [0u16; 16];
    for i in 1..16 {
        next[i] = (next[i - 1] + counts[i - 1]) << 1;
    }
    std::array::from_fn(|i| {
        let b = bits[i] as usize;
        let code = next[b];
        next[b] += (b > 0) as u16;
        if b > 0 { code.reverse_bits() >> (16 - b) } else { 0 }
    })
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
    // The last ones have rows longer than a part and more than one block of noise.
    let sizes = (1..9).flat_map(|w| (1..9).map(move |h| (w, h)));
    for (w, h) in sizes.chain([(3, 700), (1500, 900), (50000, 3)]) {
        for (color, depth, bpp) in [
            (png::ColorType::Rgb, png::BitDepth::Eight, 3),
            (png::ColorType::Rgba, png::BitDepth::Eight, 4),
            (png::ColorType::Rgb, png::BitDepth::Sixteen, 6),
            (png::ColorType::Rgba, png::BitDepth::Sixteen, 8),
        ] {
            let row = w * bpp;
            // Flat areas, gradients and noise.
            let mixed: Vec<u8> = (0..row * h)
                .map(|i| match i / row * 4 / h {
                    0 => 200,
                    1 => (i % row / 7) as u8,
                    2 => (i / 11) as u8 ^ (random() & 3) as u8,
                    _ => random() as u8,
                })
                .collect();
            // Repetitions around the longest ones that the format has.
            let mut runs = Vec::new();
            while runs.len() < row * h {
                let value = random() as u8;
                runs.resize(runs.len() + 250 + random() as usize % 20, value);
            }
            runs.truncate(row * h);
            for raw in [mixed, runs, vec![0; row * h]] {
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
}
