//! A progressive JPEG at an eighth of its size, from its DC scans alone.
//!
//! A progressive file stores each 8×8 block's average first (the DC
//! coefficient, a few percent of the file) and the detail in later scans.
//! Those averages are the picture at 1/8 scale, exactly what shrinking the
//! whole decode by eight gives, so a thumbnail needs nothing else: the
//! detail scans, nearly all of the decoding work, are stepped over.

use image::{DynamicImage, metadata::Orientation};

pub struct Small {
    pub image: DynamicImage,
    /// The whole picture's size.
    pub width: u32,
    pub height: u32,
    pub orientation: Option<Orientation>,
}

struct Comp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// Blocks kept, by the interleaved layout.
    bw: usize,
    bh: usize,
    /// Blocks a scan of this component alone holds.
    sw: usize,
    sh: usize,
    coef: Vec<i32>,
    seen: bool,
}

struct Huff {
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [usize; 17],
    vals: Vec<u8>,
}

impl Huff {
    fn new(counts: &[u8], vals: &[u8]) -> Self {
        let mut t = Huff { mincode: [0; 17], maxcode: [-1; 17], valptr: [0; 17], vals: vals.to_vec() };
        let (mut code, mut k) = (0i32, 0usize);
        for l in 1..=16 {
            let n = counts[l - 1] as i32;
            t.valptr[l] = k;
            t.mincode[l] = code;
            code += n;
            k += n as usize;
            t.maxcode[l] = if n > 0 { code - 1 } else { -1 };
            code <<= 1;
        }
        t
    }

    fn decode(&self, r: &mut Bits) -> Option<u8> {
        let mut code = 0i32;
        for l in 1..=16 {
            code = (code << 1) | r.bit() as i32;
            if code <= self.maxcode[l] {
                return self.vals.get(self.valptr[l] + (code - self.mincode[l]) as usize).copied();
            }
        }
        None
    }
}

/// Entropy-coded bits: 0xFF is followed by a stuffed zero, and anything
/// else after it is a marker, where the data ends (zeros from there).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    cur: u8,
    left: u8,
    ended: bool,
}

impl Bits<'_> {
    fn bit(&mut self) -> u32 {
        if self.left == 0 {
            self.cur = 0;
            if !self.ended {
                match (self.data.get(self.pos), self.data.get(self.pos + 1)) {
                    (Some(0xFF), Some(0)) => {
                        self.cur = 0xFF;
                        self.pos += 2;
                    }
                    (Some(0xFF), _) | (None, _) => self.ended = true,
                    (Some(&b), _) => {
                        self.cur = b;
                        self.pos += 1;
                    }
                }
            }
            self.left = 8;
        }
        self.left -= 1;
        u32::from(self.cur >> self.left) & 1
    }

    fn bits(&mut self, n: u8) -> i32 {
        (0..n).fold(0, |v, _| (v << 1) | self.bit() as i32)
    }

    /// Past a restart marker, to the next interval's first bit.
    fn restart(&mut self) {
        self.left = 0;
        self.ended = false;
        while self.data.get(self.pos) == Some(&0xFF) && self.data.get(self.pos + 1) == Some(&0xFF) {
            self.pos += 1;
        }
        if self.data.get(self.pos) == Some(&0xFF) && matches!(self.data.get(self.pos + 1), Some(0xD0..=0xD7)) {
            self.pos += 2;
        }
    }
}

/// Where the next marker is at or after `p` (not a stuffed zero, nor a
/// restart marker: those belong to the scan).
fn next_marker(data: &[u8], mut p: usize) -> usize {
    while p + 1 < data.len() {
        if data[p] == 0xFF && !matches!(data[p + 1], 0 | 0xD0..=0xD7 | 0xFF) {
            return p;
        }
        p += 1;
    }
    data.len()
}

/// The picture at an eighth of its size. None unless it's a progressive
/// JPEG, 8 bits, grey or YCbCr, at least `min_long` on its longer side:
/// anything else is for a decoder of the whole file.
pub fn decode(data: &[u8], min_long: u32) -> Option<Small> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut p = 2;
    let (mut width, mut height) = (0usize, 0usize);
    let (mut hmax, mut vmax, mut mcux, mut mcuy) = (1usize, 1usize, 0usize, 0usize);
    let mut comps: Vec<Comp> = Vec::new();
    let mut quant = [1i32; 4];
    let mut tables: [Option<Huff>; 4] = [None, None, None, None];
    let mut restart = 0usize;
    let mut orientation = None;
    let mut adobe_transform = None;

    while p + 4 <= data.len() {
        if data[p] != 0xFF || data[p + 1] == 0xFF {
            p += 1;
            continue;
        }
        let marker = data[p + 1];
        p += 2;
        match marker {
            0xD9 => break,
            0 | 0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes([data[p], data[p + 1]]));
        if len < 2 || p + len > data.len() {
            break;
        }
        let seg = &data[p + 2..p + len];
        p += len;
        match marker {
            // Progressive, Huffman coded
            0xC2 => {
                if !comps.is_empty() || seg.len() < 6 || seg[0] != 8 {
                    return None;
                }
                height = usize::from(u16::from_be_bytes([seg[1], seg[2]]));
                width = usize::from(u16::from_be_bytes([seg[3], seg[4]]));
                let n = usize::from(seg[5]);
                if width == 0 || height == 0 || !(n == 1 || n == 3) || seg.len() < 6 + n * 3 {
                    return None;
                }
                if (width.max(height) as u32) < min_long {
                    return None;
                }
                for c in seg[6..6 + n * 3].chunks(3) {
                    let (h, v) = (usize::from(c[1] >> 4), usize::from(c[1] & 15));
                    if !(1..=4).contains(&h) || !(1..=4).contains(&v) || c[2] > 3 {
                        return None;
                    }
                    comps.push(Comp { id: c[0], h, v, tq: usize::from(c[2]), bw: 0, bh: 0, sw: 0, sh: 0, coef: Vec::new(), seen: false });
                }
                if n == 1 {
                    // Alone, a component isn't interleaved whatever it says
                    (comps[0].h, comps[0].v) = (1, 1);
                }
                hmax = comps.iter().map(|c| c.h).max()?;
                vmax = comps.iter().map(|c| c.v).max()?;
                mcux = width.div_ceil(8 * hmax);
                mcuy = height.div_ceil(8 * vmax);
                for c in &mut comps {
                    (c.bw, c.bh) = (mcux * c.h, mcuy * c.v);
                    c.sw = (width * c.h).div_ceil(hmax).div_ceil(8);
                    c.sh = (height * c.v).div_ceil(vmax).div_ceil(8);
                    c.coef = vec![0; c.bw * c.bh];
                }
            }
            // Baseline, lossless, arithmetic coded
            0xC0 | 0xC1 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCF => return None,
            0xC4 => {
                let mut s = seg;
                while s.len() >= 17 {
                    let (class, slot) = (s[0] >> 4, usize::from(s[0] & 15));
                    let n: usize = s[1..17].iter().map(|&c| usize::from(c)).sum();
                    if s.len() < 17 + n {
                        return None;
                    }
                    if class == 0 && slot < 4 {
                        tables[slot] = Some(Huff::new(&s[1..17], &s[17..17 + n]));
                    }
                    s = &s[17 + n..];
                }
            }
            0xDB => {
                let mut s = seg;
                while !s.is_empty() {
                    let (wide, slot) = (s[0] >> 4 != 0, usize::from(s[0] & 15));
                    let size = if wide { 128 } else { 64 };
                    if slot > 3 || s.len() < 1 + size {
                        return None;
                    }
                    quant[slot] = if wide { i32::from(u16::from_be_bytes([s[1], s[2]])) } else { i32::from(s[1]) };
                    s = &s[1 + size..];
                }
            }
            0xDD if seg.len() >= 2 => restart = usize::from(u16::from_be_bytes([seg[0], seg[1]])),
            0xE1 if orientation.is_none() && seg.starts_with(b"Exif\0\0") => {
                orientation = Orientation::from_exif_chunk(&seg[6..]);
            }
            0xEE if seg.starts_with(b"Adobe") && seg.len() >= 12 => adobe_transform = Some(seg[11]),
            0xDA => {
                let n = usize::from(*seg.first()?);
                if comps.is_empty() || n == 0 || n > comps.len() || seg.len() < 1 + n * 2 + 3 {
                    return None;
                }
                let (ss, se, a) = (seg[1 + n * 2], seg[2 + n * 2], seg[3 + n * 2]);
                if ss == 0 && se == 0 {
                    let mut scan = Vec::with_capacity(n);
                    for c in seg[1..1 + n * 2].chunks(2) {
                        scan.push((comps.iter().position(|k| k.id == c[0])?, usize::from(c[1] >> 4)));
                    }
                    let mut r = Bits { data, pos: p, cur: 0, left: 0, ended: false };
                    dc_scan(&mut r, &mut comps, &scan, a >> 4, a & 15, &tables, restart, mcux, mcuy)?;
                    p = r.pos;
                }
                p = next_marker(data, p);
            }
            _ => {}
        }
    }

    if comps.is_empty() || comps.iter().any(|c| !c.seen) {
        return None;
    }
    // Three components that aren't YCbCr
    if comps.len() == 3 && (adobe_transform.is_some_and(|t| t != 1) || comps.iter().map(|c| c.id).eq(*b"RGB")) {
        return None;
    }

    // A block's DC coefficient is eight times its average
    let (ow, oh) = (width.div_ceil(8), height.div_ceil(8));
    let sample = |c: &Comp, x: usize, y: usize| -> i32 {
        let (bx, by) = ((x * c.h / hmax).min(c.bw - 1), (y * c.v / vmax).min(c.bh - 1));
        ((c.coef[by * c.bw + bx].wrapping_mul(quant[c.tq]).wrapping_add(4) >> 3) + 128).clamp(0, 255)
    };
    let image = if comps.len() == 1 {
        let mut out = Vec::with_capacity(ow * oh);
        for y in 0..oh {
            for x in 0..ow {
                out.push(sample(&comps[0], x, y) as u8);
            }
        }
        DynamicImage::ImageLuma8(image::GrayImage::from_raw(ow as u32, oh as u32, out)?)
    } else {
        let mut out = Vec::with_capacity(ow * oh * 3);
        for y in 0..oh {
            for x in 0..ow {
                let l = sample(&comps[0], x, y) as f32;
                let cb = (sample(&comps[1], x, y) - 128) as f32;
                let cr = (sample(&comps[2], x, y) - 128) as f32;
                let px = [l + 1.402 * cr, l - 0.344_136 * cb - 0.714_136 * cr, l + 1.772 * cb];
                out.extend(px.map(|v| v.round().clamp(0.0, 255.0) as u8));
            }
        }
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(ow as u32, oh as u32, out)?)
    };
    Some(Small { image, width: width as u32, height: height as u32, orientation })
}

/// One scan of DC coefficients: their first bits (Huffman coded, each a
/// difference from the block before), or one more bit of each.
#[allow(clippy::too_many_arguments)]
fn dc_scan(
    r: &mut Bits, comps: &mut [Comp], scan: &[(usize, usize)], high: u8, low: u8,
    tables: &[Option<Huff>; 4], restart: usize, mcux: usize, mcuy: usize,
) -> Option<()> {
    let first = high == 0;
    let low = u32::from(low);
    let mut pred = [0i32; 4];
    let block = |r: &mut Bits, comps: &mut [Comp], pred: &mut [i32; 4], ci: usize, table: usize, at: usize| -> Option<()> {
        let coef = comps[ci].coef.get_mut(at)?;
        if first {
            let size = tables.get(table)?.as_ref()?.decode(r)?;
            if size > 16 {
                return None;
            }
            let mut diff = r.bits(size);
            if size > 0 && diff < 1 << (size - 1) {
                diff -= (1 << size) - 1;
            }
            pred[ci] = pred[ci].wrapping_add(diff);
            *coef = pred[ci].wrapping_shl(low);
        } else if r.bit() == 1 {
            *coef |= 1i32.wrapping_shl(low);
        }
        Some(())
    };
    let alone = scan.len() == 1;
    let total = if alone { comps[scan[0].0].sw * comps[scan[0].0].sh } else { mcux * mcuy };
    for i in 0..total {
        if restart > 0 && i > 0 && i % restart == 0 {
            r.restart();
            pred = [0; 4];
        }
        if alone {
            let (ci, table) = scan[0];
            let (sw, bw) = (comps[ci].sw, comps[ci].bw);
            block(r, comps, &mut pred, ci, table, i / sw * bw + i % sw)?;
            continue;
        }
        let (mx, my) = (i % mcux, i / mcux);
        for &(ci, table) in scan {
            let (h, v, bw) = (comps[ci].h, comps[ci].v, comps[ci].bw);
            for y in 0..v {
                for x in 0..h {
                    block(r, comps, &mut pred, ci, table, (my * v + y) * bw + mx * h + x)?;
                }
            }
        }
    }
    if first {
        for &(ci, _) in scan {
            comps[ci].seen = true;
        }
    }
    Some(())
}
