//! Lossless JPEG (ITU T.81 process 14, `SOF3`) decoder for one-component images, as used inside
//! Blackmagic Cintel raw files (see `cri.rs`). Any predictor (1–7), precision 2–16 bits, point
//! transform and restart intervals. Samples come out as `u16`.

use crate::IoError;

fn err(msg: impl Into<String>) -> IoError {
    IoError::Unsupported(format!("lossless JPEG: {}", msg.into()))
}

/// Header facts of one lossless JPEG image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub precision: u8,
    pub predictor: u8,
}

/// Bits to look up at once; longer codes take the slow path.
const FAST_BITS: u32 = 10;

struct Huffman {
    /// For each `FAST_BITS`-bit prefix: code length (0 = longer than `FAST_BITS`) and symbol.
    fast: Vec<(u8, u8)>,
    /// Canonical decoding tables for lengths 1..=16 (index = length).
    max_code: [i32; 18],
    val_offset: [i32; 17],
    values: Vec<u8>,
}

impl Huffman {
    fn new(counts: &[u8; 16], values: &[u8]) -> Result<Self, IoError> {
        let mut fast = vec![(0u8, 0u8); 1 << FAST_BITS];
        let mut max_code = [-1i32; 18];
        let mut val_offset = [0i32; 17];
        let mut code = 0i32;
        let mut k = 0usize;
        for len in 1..=16usize {
            let n = counts[len - 1] as usize;
            val_offset[len] = k as i32 - code;
            for _ in 0..n {
                if k >= values.len() {
                    return Err(err("Huffman table is short"));
                }
                if code >> len != 0 {
                    return Err(err("Huffman table has more codes than fit"));
                }
                if len as u32 <= FAST_BITS {
                    let shift = FAST_BITS - len as u32;
                    let base = (code as usize) << shift;
                    for e in &mut fast[base..base + (1 << shift)] {
                        *e = (len as u8, values[k]);
                    }
                }
                code += 1;
                k += 1;
            }
            max_code[len] = if n > 0 { code - 1 } else { -1 };
            code <<= 1;
        }
        max_code[17] = i32::MAX;
        Ok(Self { fast, max_code, val_offset, values: values[..k].to_vec() })
    }
}

/// MSB-first bit reader over entropy-coded data: `FF 00` is a data `FF`; any other marker ends
/// the data (zeros are fed past it, as decoders do).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, acc: 0, n: 0 }
    }

    #[inline(always)]
    fn refill(&mut self) {
        while self.n <= 56 {
            let mut b = 0u64;
            if let Some(&v) = self.data.get(self.pos) {
                if v == 0xff {
                    // Otherwise a marker: stay on it, feed zeros.
                    if self.data.get(self.pos + 1) == Some(&0) {
                        b = 0xff;
                        self.pos += 2;
                    }
                } else {
                    b = v as u64;
                    self.pos += 1;
                }
            }
            self.acc |= b << (56 - self.n);
            self.n += 8;
        }
    }

    #[inline(always)]
    fn peek(&self, k: u32) -> u32 {
        (self.acc >> (64 - k)) as u32
    }

    #[inline(always)]
    fn consume(&mut self, k: u32) {
        self.acc <<= k;
        self.n -= k;
    }

    #[inline(always)]
    fn get(&mut self, k: u32) -> u32 {
        if k == 0 {
            return 0;
        }
        let v = self.peek(k);
        self.consume(k);
        v
    }

    #[inline(always)]
    fn symbol(&mut self, h: &Huffman) -> Result<u32, IoError> {
        self.refill();
        let (len, sym) = h.fast[self.peek(FAST_BITS) as usize];
        if len != 0 {
            self.consume(len as u32);
            return Ok(sym as u32);
        }
        let mut len = FAST_BITS as usize + 1;
        let mut code = self.peek(len as u32) as i32;
        while code > h.max_code[len] {
            len += 1;
            if len > 16 {
                return Err(err("bad Huffman code"));
            }
            code = self.peek(len as u32) as i32;
        }
        self.consume(len as u32);
        let i = (code + h.val_offset[len]) as usize;
        h.values.get(i).map(|&v| v as u32).ok_or_else(|| err("bad Huffman code"))
    }

    /// Skip to the next restart marker (`FF D0`..`FF D7`) and past it.
    fn restart(&mut self) -> Result<(), IoError> {
        self.acc = 0;
        self.n = 0;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xff && (0xd0..=0xd7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return Ok(());
            }
            self.pos += 1;
        }
        Err(err("restart marker missing"))
    }
}

fn be16(b: &[u8], at: usize) -> Result<usize, IoError> {
    b.get(at..at + 2).map(|s| u16::from_be_bytes([s[0], s[1]]) as usize).ok_or_else(|| err("truncated"))
}

/// Parsed markers up to the scan.
struct Parsed<'a> {
    header: Header,
    point_transform: u8,
    restart: u32,
    table: Huffman,
    scan: &'a [u8],
}

fn parse(b: &[u8]) -> Result<Parsed<'_>, IoError> {
    if !b.starts_with(&[0xff, 0xd8]) {
        return Err(err("no SOI marker"));
    }
    let mut at = 2;
    let mut sof = None;
    let mut tables: [Option<Huffman>; 4] = [None, None, None, None];
    let mut restart = 0u32;
    loop {
        // Fill bytes (FF FF ...) may come before a marker.
        while b.get(at) == Some(&0xff) && b.get(at + 1) == Some(&0xff) {
            at += 1;
        }
        let (Some(&0xff), Some(&m)) = (b.get(at), b.get(at + 1)) else {
            return Err(err("marker expected"));
        };
        at += 2;
        let len = be16(b, at)?;
        let seg = b.get(at + 2..at + len).ok_or_else(|| err("truncated segment"))?;
        match m {
            0xc3 => {
                if seg.len() < 9 {
                    return Err(err("short SOF3"));
                }
                if seg[5] != 1 {
                    return Err(err(format!("{} components (only 1 is supported)", seg[5])));
                }
                sof = Some((seg[0], be16(seg, 3)? as u32, be16(seg, 1)? as u32));
            }
            0xc0..=0xcf if m != 0xc4 && m != 0xc8 && m != 0xcc => return Err(err(format!("not lossless (SOF{})", m - 0xc0))),
            0xc4 => {
                let mut t = seg;
                while t.len() >= 17 {
                    let class_id = t[0];
                    let counts: [u8; 16] = t[1..17].try_into().unwrap();
                    let n: usize = counts.iter().map(|&c| c as usize).sum();
                    let values = t.get(17..17 + n).ok_or_else(|| err("short DHT"))?;
                    if class_id >> 4 == 0 {
                        tables[(class_id & 3) as usize] = Some(Huffman::new(&counts, values)?);
                    }
                    t = &t[17 + n..];
                }
            }
            0xdd => restart = be16(seg, 0)? as u32,
            0xda => {
                let (precision, width, height) = sof.ok_or_else(|| err("scan before SOF3"))?;
                if seg.len() < 6 || seg[0] != 1 {
                    return Err(err("scan must have one component"));
                }
                let table = tables[(seg[2] >> 4 & 3) as usize].take().ok_or_else(|| err("Huffman table missing"))?;
                let predictor = seg[3];
                let point_transform = seg[5] & 0x0f;
                if !(1..=7).contains(&predictor) {
                    return Err(err(format!("predictor {predictor}")));
                }
                if point_transform >= precision {
                    return Err(err(format!("point transform {point_transform} at {precision} bits")));
                }
                if !(2..=16).contains(&precision) || width == 0 || height == 0 {
                    return Err(err(format!("{width} x {height}, {precision} bits")));
                }
                let header = Header { width, height, precision, predictor };
                return Ok(Parsed { header, point_transform, restart, table, scan: &b[at + len..] });
            }
            0xd9 => return Err(err("no scan")),
            _ => {}
        }
        at += len;
    }
}

/// Read the header only.
pub fn header(b: &[u8]) -> Result<Header, IoError> {
    parse(b).map(|p| p.header)
}

/// Decode line by line: `put(y, line)` gets each line of samples as it is decoded.
pub fn decode_lines(b: &[u8], mut put: impl FnMut(usize, &[u16])) -> Result<Header, IoError> {
    let p = parse(b)?;
    let Header { width, height, precision, predictor } = p.header;
    let (w, h) = (width as usize, height as usize);
    let pt = p.point_transform as u32;
    let initial = 1i32 << (precision as u32 - pt - 1);
    let mask = 0xffffi32;
    let mut bits = Bits::new(p.scan);
    let mut prev = vec![0i32; w];
    let mut cur = vec![0i32; w];
    let mut line = vec![0u16; w];
    let mut until_restart = p.restart;
    let mut first_line = true;
    // The first sample, and the first after each restart marker, is predicted from `initial`.
    let mut reset = true;
    for y in 0..h {
        // Restart intervals count MCUs, one sample each here.
        for x in 0..w {
            if p.restart > 0 {
                if until_restart == 0 {
                    bits.restart()?;
                    until_restart = p.restart;
                    first_line = true;
                    reset = true;
                }
                until_restart -= 1;
            }
            let s = bits.symbol(&p.table)?;
            let diff = match s {
                0 => 0,
                16 => 32768,
                s if s < 16 => {
                    bits.refill();
                    let v = bits.get(s) as i32;
                    if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v }
                }
                _ => return Err(err("bad difference category")),
            };
            let pred = if reset {
                reset = false;
                initial
            } else if first_line {
                cur[x - 1]
            } else if x == 0 {
                prev[0]
            } else {
                let (ra, rb, rc) = (cur[x - 1], prev[x], prev[x - 1]);
                match predictor {
                    1 => ra,
                    2 => rb,
                    3 => rc,
                    4 => ra + rb - rc,
                    5 => ra + ((rb - rc) >> 1),
                    6 => rb + ((ra - rc) >> 1),
                    _ => (ra + rb) >> 1,
                }
            };
            cur[x] = (pred + diff) & mask;
        }
        for (o, &v) in line.iter_mut().zip(&cur) {
            *o = (v << pt) as u16;
        }
        put(y, &line);
        std::mem::swap(&mut prev, &mut cur);
        // A restart inside a line starts a "first line" only until the line ends.
        first_line = false;
    }
    Ok(p.header)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal lossless JPEG encoder (one component, any predictor) for tests: Huffman table of
    /// categories 0..=16 with fixed 5-bit codes.
    pub(crate) fn encode(samples: &[u16], w: usize, h: usize, precision: u8, predictor: u8) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        out.extend_from_slice(&[0xff, 0xc3, 0, 11, precision]);
        out.extend_from_slice(&(h as u16).to_be_bytes());
        out.extend_from_slice(&(w as u16).to_be_bytes());
        out.extend_from_slice(&[1, 1, 0x11, 0]);
        // 17 symbols, all of length 5.
        let mut counts = [0u8; 16];
        counts[4] = 17;
        out.extend_from_slice(&[0xff, 0xc4, 0, (2 + 17 + 17) as u8, 0]);
        out.extend_from_slice(&counts);
        out.extend((0..17).map(|v| v as u8));
        out.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, predictor, 0, 0]);
        let mut data = Vec::new();
        let (mut bitbuf, mut nbits) = (0u64, 0u32);
        let mut put = |v: u32, n: u32, data: &mut Vec<u8>| {
            bitbuf = (bitbuf << n) | v as u64;
            nbits += n;
            while nbits >= 8 {
                let b = (bitbuf >> (nbits - 8)) as u8;
                data.push(b);
                if b == 0xff {
                    data.push(0);
                }
                nbits -= 8;
            }
            nbits
        };
        let at = |x: usize, y: usize| samples[y * w + x] as i32;
        let mut left = 0; // bits waiting in `put`
        for y in 0..h {
            for x in 0..w {
                let pred = if y == 0 {
                    if x == 0 { 1 << (precision - 1) } else { at(x - 1, 0) }
                } else if x == 0 {
                    at(0, y - 1)
                } else {
                    let (ra, rb, rc) = (at(x - 1, y), at(x, y - 1), at(x - 1, y - 1));
                    match predictor {
                        1 => ra,
                        2 => rb,
                        3 => rc,
                        4 => ra + rb - rc,
                        5 => ra + ((rb - rc) >> 1),
                        6 => rb + ((ra - rc) >> 1),
                        _ => (ra + rb) >> 1,
                    }
                };
                let mut diff = (at(x, y) - pred) & 0xffff;
                if diff >= 32768 {
                    diff -= 65536;
                }
                if diff == -32768 {
                    left = put(16, 5, &mut data);
                    continue;
                }
                let s = 32 - (diff.unsigned_abs()).leading_zeros();
                left = put(s, 5, &mut data);
                if s > 0 {
                    let v = if diff < 0 { (diff - 1) as u32 & ((1 << s) - 1) } else { diff as u32 };
                    left = put(v, s, &mut data);
                }
            }
        }
        if left > 0 {
            let pad = 8 - left;
            put((1 << pad) - 1, pad, &mut data);
        }
        out.extend_from_slice(&data);
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    #[test]
    fn a_huffman_table_with_too_many_codes_is_refused() {
        // Three codes of one bit: there are only two.
        let mut counts = [0u8; 16];
        counts[0] = 3;
        assert!(Huffman::new(&counts, &[0, 1, 2]).is_err());
        counts[0] = 2;
        assert!(Huffman::new(&counts, &[0, 1]).is_ok());
        // ... and further down: after two one-bit codes nothing longer fits.
        counts[11] = 1;
        assert!(Huffman::new(&counts, &[0, 1, 2]).is_err());
    }

    #[test]
    fn round_trip_every_predictor() {
        let (w, h) = (37, 11);
        let samples: Vec<u16> = (0..w * h).map(|i| ((i * 2654435761usize) >> 7) as u16 & 0xfff).collect();
        for predictor in 1..=7 {
            let jpg = encode(&samples, w, h, 12, predictor);
            assert_eq!(header(&jpg).unwrap(), Header { width: w as u32, height: h as u32, precision: 12, predictor });
            let mut out = Vec::new();
            decode_lines(&jpg, |y, line| {
                assert_eq!(y, out.len() / w);
                out.extend_from_slice(line);
            })
            .unwrap();
            assert_eq!(out, samples, "predictor {predictor}");
        }
    }

    #[test]
    fn rejects_other_jpegs() {
        assert!(header(b"\xff\xd8\xff\xc0\x00\x0b\x08\x00\x01\x00\x01\x01\x01\x11\x00").is_err());
        assert!(header(b"nope").is_err());
    }
}
