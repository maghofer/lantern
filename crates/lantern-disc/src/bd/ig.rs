//! Blu-ray interactive graphics (IG): the menu of a clip. Segments: palettes (PDS), run-length
//! coded objects (ODS), the interactive composition (ICS: pages, button overlap groups, buttons
//! with their states, neighbours and commands) and END.

use std::collections::HashMap;

use super::mpls::HdmvCommand;
use crate::Overlay;
use crate::util::{be16, be32, slice, u8_at};

#[derive(Clone, Debug, Default)]
pub struct Button {
    pub id: u16,
    pub numeric: u16,
    pub auto_action: bool,
    pub x: u16,
    pub y: u16,
    pub up: u16,
    pub down: u16,
    pub left: u16,
    pub right: u16,
    /// First and last object of each state (the first is shown; the rest animate).
    pub normal: (u16, u16),
    pub selected: (u16, u16),
    pub activated: (u16, u16),
    pub commands: Vec<HdmvCommand>,
}

/// Button overlap group: buttons on the same spot, one shown at a time.
#[derive(Clone, Debug, Default)]
pub struct Bog {
    pub default_button: u16,
    pub buttons: Vec<Button>,
}

#[derive(Clone, Debug, Default)]
pub struct Page {
    pub id: u8,
    pub default_selected: u16,
    pub default_activated: u16,
    pub palette: u8,
    pub bogs: Vec<Bog>,
}

/// An object: palette indexes, row by row.
#[derive(Clone, Debug, Default)]
pub struct Object {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Menu {
    pub width: u16,
    pub height: u16,
    /// Pop-up menu (shown on request) rather than always on.
    pub popup: bool,
    pub pages: Vec<Page>,
    /// Palettes by id: RGBA per index.
    pub palettes: HashMap<u8, Vec<[u8; 4]>>,
    pub objects: HashMap<u16, Object>,
}

/// Decode an object's run-length data.
fn rle(data: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut px = vec![0u8; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: &mut usize, y: usize, n: usize, c: u8| {
        if y < h {
            let n = n.min(w.saturating_sub(*x));
            px[y * w + *x..y * w + *x + n].fill(c);
            *x += n;
        }
    };
    while i < data.len() && y < h {
        let b = data[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let f = u8_at(data, i);
        i += 1;
        if f == 0 {
            x = 0;
            y += 1;
            continue;
        }
        let long = f & 0x40 != 0;
        let mut n = (f & 0x3F) as usize;
        if long {
            n = n << 8 | u8_at(data, i) as usize;
            i += 1;
        }
        let c = if f & 0x80 != 0 {
            i += 1;
            u8_at(data, i - 1)
        } else {
            0
        };
        put(&mut x, y, n, c);
    }
    px
}

/// A palette entry (Y, Cr, Cb, alpha) as RGBA (BT.709, limited range).
fn rgba(y: u8, cr: u8, cb: u8, a: u8) -> [u8; 4] {
    let (y, cr, cb) = (y as f32 - 16.0, cr as f32 - 128.0, cb as f32 - 128.0);
    let c = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    [c(1.164 * y + 1.793 * cr), c(1.164 * y - 0.213 * cb - 0.533 * cr), c(1.164 * y + 2.112 * cb), a]
}

/// Skip an effect sequence (windows and effects), returning the offset after it.
fn skip_effects(b: &[u8], mut o: usize) -> usize {
    let windows = u8_at(b, o) as usize;
    o += 1 + 9 * windows;
    let effects = u8_at(b, o) as usize;
    o += 1;
    for _ in 0..effects {
        let objs = u8_at(b, o + 4) as usize;
        o += 5;
        for _ in 0..objs {
            let cropped = u8_at(b, o + 3) & 0x80 != 0;
            o += 8 + if cropped { 8 } else { 0 };
        }
    }
    o
}

fn parse_ics(b: &[u8], menu: &mut Menu) {
    menu.width = be16(b, 0);
    menu.height = be16(b, 2);
    // Video descriptor 5, composition descriptor 3, sequence descriptor 1, data length 3.
    let mut o = 12;
    let models = u8_at(b, o);
    o += 1;
    menu.popup = models & 0x40 != 0;
    if models & 0x80 == 0 {
        o += 10; // composition and selection timeouts (multiplexed stream model)
    }
    o += 3; // user timeout
    let n_pages = u8_at(b, o) as usize;
    o += 1;
    for _ in 0..n_pages {
        let id = u8_at(b, o);
        o += 2 + 8; // id, version, UO mask
        o = skip_effects(b, o);
        o = skip_effects(b, o);
        let mut page = Page { id, ..Default::default() };
        o += 1; // animation frame rate
        page.default_selected = be16(b, o);
        page.default_activated = be16(b, o + 2);
        page.palette = u8_at(b, o + 4);
        let n_bogs = u8_at(b, o + 5) as usize;
        o += 6;
        for _ in 0..n_bogs {
            let mut bog = Bog { default_button: be16(b, o), ..Default::default() };
            let n_buttons = u8_at(b, o + 2) as usize;
            o += 3;
            for _ in 0..n_buttons {
                let mut k = Button {
                    id: be16(b, o),
                    numeric: be16(b, o + 2),
                    auto_action: u8_at(b, o + 4) & 0x80 != 0,
                    x: be16(b, o + 5),
                    y: be16(b, o + 7),
                    up: be16(b, o + 9),
                    down: be16(b, o + 11),
                    left: be16(b, o + 13),
                    right: be16(b, o + 15),
                    normal: (be16(b, o + 17), be16(b, o + 19)),
                    ..Default::default()
                };
                // normal: start, end, repeat flag; selected: sound, start, end, repeat flag;
                // activated: sound, start, end.
                o += 22;
                k.selected = (be16(b, o + 1), be16(b, o + 3));
                o += 6;
                k.activated = (be16(b, o + 1), be16(b, o + 3));
                o += 5;
                let n_cmds = be16(b, o) as usize;
                o += 2;
                k.commands = (0..n_cmds).map(|i| [be32(b, o + 12 * i), be32(b, o + 12 * i + 4), be32(b, o + 12 * i + 8)]).collect();
                o += 12 * n_cmds;
                bog.buttons.push(k);
            }
            page.bogs.push(bog);
        }
        menu.pages.push(page);
    }
}

/// Has `stream` (IG PES payloads joined) a complete display set (an ICS and the END after it)?
pub fn complete(stream: &[u8]) -> bool {
    let mut o = 0;
    let mut ics = false;
    while o + 3 <= stream.len() {
        let (ty, len) = (stream[o], be16(stream, o + 1) as usize);
        if o + 3 + len > stream.len() {
            return false;
        }
        match ty {
            0x18 => ics = true,
            0x80 if ics => return true,
            _ => {}
        }
        o += 3 + len;
    }
    false
}

/// Parse the first display set of an IG stream (PES payloads joined).
pub fn parse(stream: &[u8]) -> Option<Menu> {
    let mut menu = Menu::default();
    let mut ics_data: Vec<u8> = Vec::new();
    let mut ics_seen = false;
    let mut ods: HashMap<u16, (u16, u16, Vec<u8>)> = HashMap::new();
    let mut o = 0;
    while o + 3 <= stream.len() {
        let (ty, len) = (stream[o], be16(stream, o + 1) as usize);
        let s = slice(stream, o + 3, len);
        o += 3 + len;
        match ty {
            0x14 => {
                let id = u8_at(s, 0);
                let mut pal = vec![[0u8; 4]; 256];
                for e in s[2.min(s.len())..].as_chunks::<5>().0 {
                    pal[e[0] as usize] = rgba(e[1], e[2], e[3], e[4]);
                }
                menu.palettes.insert(id, pal);
            }
            0x15 => {
                let id = be16(s, 0);
                let seq = u8_at(s, 3);
                if seq & 0x80 != 0 {
                    // First fragment: data length (3), width, height, then data.
                    ods.insert(id, (be16(s, 7), be16(s, 9), slice(s, 11, usize::MAX).to_vec()));
                } else if let Some(e) = ods.get_mut(&id) {
                    e.2.extend_from_slice(slice(s, 4, usize::MAX));
                }
            }
            0x18 => {
                // The composition may be split over several ICS segments: the first carries the
                // descriptors and the data length.
                let seq = u8_at(s, 8);
                if seq & 0x80 != 0 || !ics_seen {
                    ics_data = s.to_vec();
                    ics_seen = true;
                } else {
                    ics_data.extend_from_slice(slice(s, 9, usize::MAX));
                }
            }
            0x80 if ics_seen => break,
            _ => {}
        }
    }
    if !ics_seen {
        return None;
    }
    parse_ics(&ics_data, &mut menu);
    for (id, (w, h, data)) in ods {
        let pixels = rle(&data, w as usize, h as usize);
        menu.objects.insert(id, Object { width: w, height: h, pixels });
    }
    Some(menu)
}

/// Which state a button is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Normal,
    Selected,
    Activated,
}

impl Menu {
    pub fn page(&self, id: u8) -> Option<&Page> {
        self.pages.iter().find(|p| p.id == id).or(self.pages.first())
    }

    /// Draw page `page`: in each button group its shown button (`shown(bog)`), in the state
    /// `state(button id)`. The overlay covers the drawn buttons only.
    pub fn render(&self, page: &Page, shown: &dyn Fn(&Bog) -> Option<u16>, state: &dyn Fn(u16) -> State) -> Option<Overlay> {
        let pal = self.palettes.get(&page.palette).or_else(|| self.palettes.values().next())?;
        let mut draws: Vec<(&Object, u16, u16)> = Vec::new();
        for bog in &page.bogs {
            let Some(id) = shown(bog) else { continue };
            let Some(k) = bog.buttons.iter().find(|k| k.id == id) else { continue };
            let obj = match state(id) {
                State::Normal => k.normal.0,
                State::Selected => k.selected.0,
                State::Activated => k.activated.0,
            };
            if let Some(o) = self.objects.get(&obj) {
                draws.push((o, k.x, k.y));
            }
        }
        let x0 = draws.iter().map(|d| d.1).min()? as u32;
        let y0 = draws.iter().map(|d| d.2).min()? as u32;
        let x1 = draws.iter().map(|d| d.1 as u32 + d.0.width as u32).max()?;
        let y1 = draws.iter().map(|d| d.2 as u32 + d.0.height as u32).max()?;
        let (w, h) = (x1 - x0, y1 - y0);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for (o, x, y) in draws {
            for row in 0..o.height as u32 {
                for col in 0..o.width as u32 {
                    let c = pal[o.pixels[(row * o.width as u32 + col) as usize] as usize];
                    if c[3] == 0 {
                        continue;
                    }
                    let i = (((y as u32 - y0 + row) * w + (x as u32 - x0 + col)) * 4) as usize;
                    rgba[i..i + 4].copy_from_slice(&c);
                }
            }
        }
        Some(Overlay { x: x0, y: y0, width: w, height: h, rgba })
    }

    /// The button with `id` on `page` and its size (from its normal object).
    pub fn button<'a>(&'a self, page: &'a Page, id: u16) -> Option<(&'a Button, u16, u16)> {
        let k = page.bogs.iter().flat_map(|b| &b.buttons).find(|k| k.id == id)?;
        let o = self.objects.get(&k.normal.0).or_else(|| self.objects.get(&k.selected.0));
        Some((k, o.map_or(0, |o| o.width), o.map_or(0, |o| o.height)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_lengths() {
        // Row 0: pixel 5, then 3 pixels of colour 0, then 2 pixels of colour 7; end of line.
        // Row 1: 70 pixels (long form) of colour 9 → clipped to the width.
        let data = [5, 0, 0x03, 0, 0x82, 7, 0, 0, 0, 0xC0, 70, 9, 0, 0];
        let px = rle(&data, 6, 2);
        assert_eq!(&px[..6], &[5, 0, 0, 0, 7, 7]);
        assert_eq!(&px[6..], &[9; 6]);
    }
}
