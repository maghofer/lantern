//! DVD subpicture units: run-length coded 2-bit pictures with a display control sequence
//! (colours, contrasts, area, field offsets). Used for menu buttons.
//!
//! Format from dvd.sourceforge.net/dvdinfo/spu.html.

use crate::Overlay;
use crate::util::{be16, u8_at};

/// A decoded subpicture: pixel codes 0-3 over its display area.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubPicture {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// One code (0 background, 1 pattern, 2 emphasis 1, 3 emphasis 2) per pixel, row by row.
    pub codes: Vec<u8>,
    /// Palette index and contrast (0 transparent .. 15 opaque) per code, outside buttons.
    pub color: [u8; 4],
    pub contrast: [u8; 4],
    /// Shown even when subtitles are off (menus).
    pub forced: bool,
}

/// Reads nibbles from a byte slice.
struct Nibbles<'a> {
    b: &'a [u8],
    /// Position in nibbles.
    pos: usize,
}

impl Nibbles<'_> {
    fn next(&mut self) -> u16 {
        let byte = u8_at(self.b, self.pos / 2);
        let v = if self.pos.is_multiple_of(2) { byte >> 4 } else { byte & 0x0F };
        self.pos += 1;
        v as u16
    }

    fn align(&mut self) {
        self.pos = self.pos.div_ceil(2) * 2;
    }
}

/// Decode one field's lines (every other line, from `first`) at nibble position `start`.
fn decode_field(b: &[u8], start: usize, first: usize, sp: &mut SubPicture) {
    let (w, h) = (sp.width as usize, sp.height as usize);
    let mut r = Nibbles { b, pos: start * 2 };
    let mut y = first;
    while y < h {
        let mut x = 0;
        while x < w {
            if r.pos / 2 >= b.len() {
                return;
            }
            let mut v = r.next();
            if v < 0x4 {
                v = v << 4 | r.next();
                if v < 0x10 {
                    v = v << 4 | r.next();
                    if v < 0x40 {
                        v = v << 4 | r.next();
                    }
                }
            }
            let code = (v & 3) as u8;
            let mut run = (v >> 2) as usize;
            if run == 0 {
                run = w - x; // to the end of the line
            }
            let run = run.min(w - x);
            sp.codes[y * w + x..y * w + x + run].fill(code);
            x += run;
        }
        r.align();
        y += 2;
    }
}

/// Decode a subpicture unit (its first display control sequence).
pub fn decode(unit: &[u8]) -> Option<SubPicture> {
    let size = be16(unit, 0) as usize;
    let mut dcsq = be16(unit, 2) as usize;
    if size > unit.len() || dcsq + 4 > unit.len() {
        return None;
    }
    let mut sp = SubPicture::default();
    let (mut top, mut bottom) = (0usize, 0usize);
    let mut area = None;
    // Follow the sequences until the area and field offsets are known (usually in the first).
    for _ in 0..8 {
        let next = be16(unit, dcsq + 2) as usize;
        let mut o = dcsq + 4;
        while o < unit.len() {
            let cmd = unit[o];
            o += 1;
            match cmd {
                0x00 => sp.forced = true,
                0x01 | 0x02 => {}
                0x03 => {
                    let v = be16(unit, o);
                    sp.color = [(v & 0xF) as u8, (v >> 4 & 0xF) as u8, (v >> 8 & 0xF) as u8, (v >> 12) as u8];
                    o += 2;
                }
                0x04 => {
                    let v = be16(unit, o);
                    sp.contrast = [(v & 0xF) as u8, (v >> 4 & 0xF) as u8, (v >> 8 & 0xF) as u8, (v >> 12) as u8];
                    o += 2;
                }
                0x05 => {
                    let b = |i: usize| u8_at(unit, o + i) as u16;
                    let (x0, x1) = (b(0) << 4 | b(1) >> 4, (b(1) & 0xF) << 8 | b(2));
                    let (y0, y1) = (b(3) << 4 | b(4) >> 4, (b(4) & 0xF) << 8 | b(5));
                    area = Some((x0, x1, y0, y1));
                    o += 6;
                }
                0x06 => {
                    top = be16(unit, o) as usize;
                    bottom = be16(unit, o + 2) as usize;
                    o += 4;
                }
                0x07 => o += be16(unit, o) as usize,
                _ => break, // 0xFF end, or unknown
            }
        }
        if area.is_some() && top != 0 || next == dcsq || next + 4 > unit.len() {
            break;
        }
        dcsq = next;
    }
    let (x0, x1, y0, y1) = area?;
    if x1 < x0 || y1 < y0 {
        return None;
    }
    sp.x = x0;
    sp.y = y0;
    sp.width = x1 - x0 + 1;
    sp.height = y1 - y0 + 1;
    sp.codes = vec![0; sp.width as usize * sp.height as usize];
    let data = &unit[..size.min(unit.len())];
    decode_field(data, top, 0, &mut sp);
    decode_field(data, bottom, 1, &mut sp);
    Some(sp)
}

/// A palette entry (Y, Cr, Cb) as RGB (BT.601, limited range).
pub fn ycrcb_to_rgb(p: [u8; 3]) -> [u8; 3] {
    let (y, cr, cb) = (p[0] as f32 - 16.0, p[1] as f32 - 128.0, p[2] as f32 - 128.0);
    let c = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    [c(1.164 * y + 1.596 * cr), c(1.164 * y - 0.813 * cr - 0.392 * cb), c(1.164 * y + 2.017 * cb)]
}

/// A button's area (x0, x1, y0, y1, inclusive) with its colours and contrasts per pixel code.
pub type ButtonLook = ((u16, u16, u16, u16), [u8; 4], [u8; 4]);

/// Render `sp` with `palette`: its own colours everywhere, and inside `button` (x0, x1, y0, y1,
/// inclusive, picture coordinates) the button's colours and contrasts.
pub fn render(sp: &SubPicture, palette: &[[u8; 3]; 16], button: Option<ButtonLook>) -> Overlay {
    let rgb: Vec<[u8; 3]> = palette.iter().map(|&p| ycrcb_to_rgb(p)).collect();
    let (w, h) = (sp.width as usize, sp.height as usize);
    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        let py = sp.y as usize + row;
        for col in 0..w {
            let px = sp.x as usize + col;
            let code = sp.codes[row * w + col] as usize;
            let (ci, k) = match button {
                Some(((x0, x1, y0, y1), c, k)) if (x0 as usize..=x1 as usize).contains(&px) && (y0 as usize..=y1 as usize).contains(&py) => (c[code], k[code]),
                _ => (sp.color[code], sp.contrast[code]),
            };
            let o = (row * w + col) * 4;
            let c = rgb[ci as usize & 15];
            rgba[o..o + 3].copy_from_slice(&c);
            rgba[o + 3] = (k as u32 * 255 / 15) as u8;
        }
    }
    Overlay { x: sp.x as u32, y: sp.y as u32, width: w as u32, height: h as u32, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x2 unit: top line codes 1,1,2,2; bottom line all 3 (to end of line).
    #[test]
    fn decodes_runs_and_fields() {
        // Pixel data: top field "2 of code 1" = n=2,c=1 → 0b1001 = 0x9; "2 of code 2" = 0b1010 = 0xA → byte 0x9A.
        // Bottom field: end of line, code 3 → 16-bit 0x0003 → bytes 00 03.
        let mut u = vec![0, 0, 0, 0, 0x9A, 0x00, 0x03];
        let dcsq = u.len();
        u.extend_from_slice(&[0, 0, (dcsq >> 8) as u8, dcsq as u8]);
        u.extend_from_slice(&[0x00, 0x03, 0x32, 0x10, 0x04, 0xFF, 0xF0]);
        u.extend_from_slice(&[0x05, 0x00, 0x00, 0x03, 0x00, 0x00, 0x01]); // x 0..3, y 0..1
        u.extend_from_slice(&[0x06, 0x00, 0x04, 0x00, 0x05, 0xFF]);
        let n = u.len();
        u[0] = (n >> 8) as u8;
        u[1] = n as u8;
        u[2] = (dcsq >> 8) as u8;
        u[3] = dcsq as u8;
        let sp = decode(&u).unwrap();
        assert_eq!((sp.width, sp.height, sp.forced), (4, 2, true));
        assert_eq!(sp.codes, vec![1, 1, 2, 2, 3, 3, 3, 3]);
        assert_eq!(sp.color, [0, 1, 2, 3]);
        assert_eq!(sp.contrast, [0, 15, 15, 15]);
        let o = render(&sp, &[[235, 128, 128]; 16], Some(((0, 1, 0, 0), [0; 4], [0; 4])));
        assert_eq!(o.rgba[3], 0, "inside the button: its contrast");
        assert_eq!(o.rgba[2 * 4 + 3], 255);
        assert_eq!(&o.rgba[8..11], &[255, 255, 255]);
    }
}
