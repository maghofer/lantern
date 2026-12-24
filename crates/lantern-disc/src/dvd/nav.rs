//! DVD program stream packs: NAV packs (PCI: presentation times, menu buttons) and subpicture
//! units, read straight from the VOB sectors (2048-byte packs).
//!
//! PCI layout from dvd.sourceforge.net/dvdinfo/pci_pkt.html.

use lantern_core::ByteSource;

use super::ifo::Command;
use crate::util::{be16, be32, slice, u8_at};

const SECTOR: usize = 2048;

/// The presentation start time (90 kHz) of the VOBU starting at byte 0 of `src`, from its NAV
/// pack. `None` if the first sector is not a NAV pack.
pub fn vobu_start_ptm(src: &dyn ByteSource) -> Option<u32> {
    let mut b = [0u8; SECTOR];
    src.read_exact_at(0, &mut b).ok()?;
    pci_of(&b).map(|p| be32(p, 0x0C))
}

/// The PCI data of a NAV pack sector (`None` for other packs).
fn pci_of(sector: &[u8]) -> Option<&[u8]> {
    (slice(sector, 0, 4) == [0, 0, 1, 0xBA] && slice(sector, 0x26, 4) == [0, 0, 1, 0xBF] && u8_at(sector, 0x2C) == 0).then(|| slice(sector, 0x2D, 0x3D4))
}

/// A menu button (coordinates in the picture, inclusive).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Button {
    /// Colour scheme (1-3; 0 none).
    pub color: u8,
    pub x0: u16,
    pub x1: u16,
    pub y0: u16,
    pub y1: u16,
    pub auto_action: bool,
    /// Neighbours (1-based button numbers).
    pub up: u8,
    pub down: u8,
    pub left: u8,
    pub right: u8,
    pub command: Command,
}

/// Highlight information: the buttons of a menu and their colours.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Highlight {
    pub buttons: Vec<Button>,
    /// Per colour scheme 1-3: selection and action colours (4 palette indexes each for pixel
    /// codes 0-3) and contrasts (0-15).
    pub schemes: [Scheme; 3],
    /// Button forced selected / activated on display (1-based; 0 none).
    pub force_select: u8,
    pub force_action: u8,
    /// Numerically selectable buttons.
    pub numeric: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scheme {
    pub select_color: [u8; 4],
    pub select_contrast: [u8; 4],
    pub action_color: [u8; 4],
    pub action_contrast: [u8; 4],
}

/// Four nibbles of a 16-bit value as values for pixel codes 0..3 (the high nibble is code 3).
fn nibbles(v: u16) -> [u8; 4] {
    [(v & 0xF) as u8, (v >> 4 & 0xF) as u8, (v >> 8 & 0xF) as u8, (v >> 12 & 0xF) as u8]
}

/// The highlight information of a PCI, if it has any (status 0: none).
pub fn highlight(pci: &[u8]) -> Option<Highlight> {
    if be16(pci, 0x60) & 3 == 0 {
        return None;
    }
    let btn_md = be16(pci, 0x6E);
    let groups = ((btn_md >> 12) & 3).max(1) as usize;
    let n = (u8_at(pci, 0x71) as usize).min(36);
    let mut schemes = [Scheme::default(); 3];
    for (i, s) in schemes.iter_mut().enumerate() {
        let o = 0x76 + 8 * i;
        *s = Scheme {
            select_color: nibbles(be16(pci, o)),
            select_contrast: nibbles(be16(pci, o + 2)),
            action_color: nibbles(be16(pci, o + 4)),
            action_contrast: nibbles(be16(pci, o + 6)),
        };
    }
    // With several button groups (one per display mode), the table is split between them:
    // the first group is for the normal display.
    let per_group = 36 / groups;
    let buttons = (0..n.min(per_group))
        .map(|i| {
            let b = slice(pci, 0x8E + 18 * i, 18);
            let mut command = [0u8; 8];
            command.copy_from_slice(slice(b, 10, 8).get(..8).unwrap_or(&[0; 8]));
            Button {
                color: u8_at(b, 0) >> 6,
                x0: ((u8_at(b, 0) as u16 & 0x3F) << 4) | (u8_at(b, 1) as u16 >> 4),
                x1: ((u8_at(b, 1) as u16 & 0x03) << 8) | u8_at(b, 2) as u16,
                auto_action: u8_at(b, 3) >> 6 != 0,
                y0: ((u8_at(b, 3) as u16 & 0x3F) << 4) | (u8_at(b, 4) as u16 >> 4),
                y1: ((u8_at(b, 4) as u16 & 0x03) << 8) | u8_at(b, 5) as u16,
                up: u8_at(b, 6) & 0x3F,
                down: u8_at(b, 7) & 0x3F,
                left: u8_at(b, 8) & 0x3F,
                right: u8_at(b, 9) & 0x3F,
                command,
            }
        })
        .collect();
    Some(Highlight { buttons, schemes, force_select: u8_at(pci, 0x74), force_action: u8_at(pci, 0x75), numeric: u8_at(pci, 0x72) })
}

/// What a menu cell holds besides its video: the buttons (from the first NAV pack with
/// highlight information) and the first complete subpicture unit of each stream.
#[derive(Clone, Debug, Default)]
pub struct MenuData {
    pub highlight: Option<Highlight>,
    /// (subpicture stream 0-31, unit bytes).
    pub spus: Vec<(u8, Vec<u8>)>,
}

/// Read the packs of `src` (at most `max_bytes`) for buttons and subpictures.
pub fn menu_data(src: &dyn ByteSource, max_bytes: u64) -> MenuData {
    let mut out = MenuData::default();
    let mut partial: Vec<(u8, Vec<u8>, usize)> = Vec::new(); // stream, bytes, size
    let len = src.len().min(max_bytes);
    let mut buf = vec![0u8; 64 * SECTOR];
    let mut pos = 0u64;
    while pos < len {
        let n = ((len - pos) as usize).min(buf.len());
        if src.read_exact_at(pos, &mut buf[..n]).is_err() {
            break;
        }
        for sector in buf[..n].chunks(SECTOR) {
            if out.highlight.is_none()
                && let Some(p) = pci_of(sector)
            {
                out.highlight = highlight(p);
            }
            for (stream, payload, starts) in spu_payloads(sector) {
                if out.spus.iter().any(|s| s.0 == stream) {
                    continue;
                }
                let i = match partial.iter().position(|p| p.0 == stream) {
                    Some(i) => i,
                    None if starts && payload.len() >= 2 => {
                        partial.push((stream, Vec::new(), be16(payload, 0) as usize));
                        partial.len() - 1
                    }
                    None => continue,
                };
                partial[i].1.extend_from_slice(payload);
                if partial[i].1.len() >= partial[i].2 {
                    let (s, mut b, size) = partial.swap_remove(i);
                    b.truncate(size);
                    out.spus.push((s, b));
                }
            }
        }
        if out.highlight.is_some() && !out.spus.is_empty() && partial.is_empty() {
            break;
        }
        pos += n as u64;
    }
    out
}

/// Subpicture payloads in one pack: (stream, bytes, starts a unit (has a PTS)).
fn spu_payloads(p: &[u8]) -> Vec<(u8, &[u8], bool)> {
    let mut out = Vec::new();
    if slice(p, 0, 4) != [0, 0, 1, 0xBA] {
        return out;
    }
    let mut o = 14 + (u8_at(p, 13) & 7) as usize;
    while o + 6 <= p.len() && slice(p, o, 3) == [0, 0, 1] {
        let id = u8_at(p, o + 3);
        let plen = be16(p, o + 4) as usize;
        let body = o + 6;
        if id == 0xBD {
            let hlen = u8_at(p, body + 2) as usize;
            let has_pts = u8_at(p, body + 1) & 0x80 != 0;
            let data = body + 3 + hlen;
            let end = (body + plen).min(p.len());
            if data < end {
                let sub = p[data];
                if (0x20..0x40).contains(&sub) {
                    out.push((sub - 0x20, &p[data + 1..end], has_pts));
                }
            }
        }
        o = body + plen;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_fields() {
        let mut pci = vec![0u8; 0x3D4];
        pci[0x61] = 1; // new highlight information
        pci[0x71] = 1; // one button
        // Button 1: colour 1, x 45..674, auto action off, y 126..153, neighbours 4/2/4/2.
        let b = &mut pci[0x8E..0x8E + 18];
        let (x0, x1, y0, y1) = (45u16, 674u16, 126u16, 153u16);
        b[0] = 0x40 | (x0 >> 4) as u8;
        b[1] = ((x0 & 0xF) << 4) as u8 | (x1 >> 8) as u8;
        b[2] = x1 as u8;
        b[3] = (y0 >> 4) as u8;
        b[4] = ((y0 & 0xF) << 4) as u8 | (y1 >> 8) as u8;
        b[5] = y1 as u8;
        b[6..10].copy_from_slice(&[4, 2, 4, 2]);
        b[10] = 0x30;
        let h = highlight(&pci).unwrap();
        let btn = &h.buttons[0];
        assert_eq!((btn.color, btn.x0, btn.x1, btn.y0, btn.y1), (1, 45, 674, 126, 153));
        assert_eq!((btn.up, btn.down, btn.left, btn.right), (4, 2, 4, 2));
        assert_eq!(btn.command[0], 0x30);
    }
}
