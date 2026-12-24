//! DVD-Video information files: `VIDEO_TS.IFO` (the video manager: first play, titles, the
//! VMG menus) and `VTS_nn_0.IFO` (a title set: its titles' program chains, chapters, menus).
//!
//! Layouts from the DVD-Video information pages at dvd.sourceforge.net (mpucoder). Table offsets
//! are sectors from the start of the IFO; program chain offsets are bytes.

use crate::util::{be16, be32, slice, u8_at};

const SECTOR: usize = 2048;

pub type Command = [u8; 8];

/// Frame rate of a BCD playback time.
fn bcd_rate(b: u8) -> u32 {
    match b >> 6 {
        1 => 25,
        3 => 30,
        _ => 25,
    }
}

/// A BCD playback time (hh:mm:ss:ff, the frame byte's top bits giving the rate) in frames, and
/// its nominal rate (25 or 30).
pub fn bcd_frames(t: &[u8]) -> (usize, u32) {
    let b = |i: usize| crate::util::bcd(u8_at(t, i)) as usize;
    let rate = bcd_rate(u8_at(t, 3));
    let ff = crate::util::bcd(u8_at(t, 3) & 0x3F) as usize;
    (((b(0) * 60 + b(1)) * 60 + b(2)) * rate as usize + ff, rate)
}

#[derive(Clone, Debug, Default)]
pub struct Cell {
    /// 0 normal, 1 first, 2 middle, 3 last of a block.
    pub block_mode: u8,
    /// 1 = angle block.
    pub block_type: u8,
    pub interleaved: bool,
    /// Seconds to hold the last frame (255: until the user acts).
    pub still: u8,
    /// Cell command number (1-based; 0 none).
    pub command: u8,
    pub frames: usize,
    pub rate: u32,
    /// Sectors from the start of the VOBS: first VOBU start, last VOBU end.
    pub first_sector: u32,
    pub last_sector: u32,
    pub vob_id: u16,
    pub cell_id: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Pgc {
    /// Entry cell (1-based) of each program.
    pub programs: Vec<u8>,
    pub cells: Vec<Cell>,
    pub pre: Vec<Command>,
    pub post: Vec<Command>,
    pub cell_commands: Vec<Command>,
    pub next: u16,
    pub prev: u16,
    pub goup: u16,
    pub still: u8,
    /// Colour lookup table: (Y, Cr, Cb) per entry.
    pub palette: [[u8; 3]; 16],
    /// Audio stream control: physical stream for each logical one (None: not available).
    pub audio: [Option<u8>; 8],
    /// Subpicture stream control: (4:3, wide, letterbox, pan&scan) physical stream per logical one.
    pub subpicture: [Option<[u8; 4]>; 32],
    pub frames: usize,
    pub rate: u32,
}

impl Pgc {
    fn parse(b: &[u8]) -> Pgc {
        let n_programs = u8_at(b, 2) as usize;
        let n_cells = u8_at(b, 3) as usize;
        let (frames, rate) = bcd_frames(slice(b, 4, 4));
        let mut audio = [None; 8];
        for (i, a) in audio.iter_mut().enumerate() {
            let v = be16(b, 0x0C + 2 * i);
            if v & 0x8000 != 0 {
                *a = Some(((v >> 8) & 0x07) as u8);
            }
        }
        let mut subpicture = [None; 32];
        for (i, s) in subpicture.iter_mut().enumerate() {
            let o = 0x1C + 4 * i;
            if u8_at(b, o) & 0x80 != 0 {
                *s = Some([u8_at(b, o) & 0x1F, u8_at(b, o + 1) & 0x1F, u8_at(b, o + 2) & 0x1F, u8_at(b, o + 3) & 0x1F]);
            }
        }
        let mut palette = [[0u8; 3]; 16];
        for (i, p) in palette.iter_mut().enumerate() {
            let o = 0xA4 + 4 * i;
            *p = [u8_at(b, o + 1), u8_at(b, o + 2), u8_at(b, o + 3)];
        }
        let (cmd_o, prog_o, cell_o, pos_o) = (be16(b, 0xE4) as usize, be16(b, 0xE6) as usize, be16(b, 0xE8) as usize, be16(b, 0xEA) as usize);
        let cmds = |o: usize, n: usize| -> Vec<Command> {
            (0..n)
                .map(|i| {
                    let mut c = [0u8; 8];
                    let s = slice(b, o + 8 * i, 8);
                    c[..s.len()].copy_from_slice(s);
                    c
                })
                .collect()
        };
        let (mut pre, mut post, mut cell_commands) = (Vec::new(), Vec::new(), Vec::new());
        if cmd_o != 0 {
            let (np, nq, nc) = (be16(b, cmd_o) as usize, be16(b, cmd_o + 2) as usize, be16(b, cmd_o + 4) as usize);
            pre = cmds(cmd_o + 8, np.min(128));
            post = cmds(cmd_o + 8 + np * 8, nq.min(128));
            cell_commands = cmds(cmd_o + 8 + (np + nq) * 8, nc.min(128));
        }
        let programs = if prog_o != 0 { slice(b, prog_o, n_programs).to_vec() } else { Vec::new() };
        let mut cells = Vec::with_capacity(n_cells);
        if cell_o != 0 {
            for i in 0..n_cells {
                let c = slice(b, cell_o + 24 * i, 24);
                let (frames, rate) = bcd_frames(slice(c, 4, 4));
                let flags = u8_at(c, 0);
                cells.push(Cell {
                    block_mode: flags >> 6,
                    block_type: (flags >> 4) & 3,
                    interleaved: flags & 0x04 != 0,
                    still: u8_at(c, 2),
                    command: u8_at(c, 3),
                    frames,
                    rate,
                    first_sector: be32(c, 8),
                    last_sector: be32(c, 20),
                    vob_id: if pos_o != 0 { be16(b, pos_o + 4 * i) } else { 0 },
                    cell_id: if pos_o != 0 { u8_at(b, pos_o + 4 * i + 3) } else { 0 },
                });
            }
        }
        Pgc {
            programs,
            cells,
            pre,
            post,
            cell_commands,
            next: be16(b, 0x9C),
            prev: be16(b, 0x9E),
            goup: be16(b, 0xA0),
            still: u8_at(b, 0xA2),
            palette,
            audio,
            subpicture,
            frames,
            rate,
        }
    }

    /// The program (1-based) that cell `cell` (1-based) belongs to.
    pub fn program_of(&self, cell: usize) -> usize {
        self.programs.iter().rposition(|&c| c as usize <= cell).map_or(1, |i| i + 1)
    }
}

/// A title in the VMG's title table.
#[derive(Clone, Debug, Default)]
pub struct TitleEntry {
    pub angles: u8,
    pub chapters: u16,
    pub vts: u8,
    /// Title number within its title set.
    pub vts_ttn: u8,
}

/// A program chain in a PGC table, with its flags.
#[derive(Clone, Debug, Default)]
pub struct PgcEntry {
    /// Entry PGC (of a title or menu).
    pub entry: bool,
    /// Title PGCs: the VTS title number. Menu PGCs: the menu type (2 title, 3 root,
    /// 4 subpicture, 5 audio, 6 angle, 7 chapter).
    pub id: u8,
    pub pgc: Pgc,
}

/// A menu language unit.
#[derive(Clone, Debug, Default)]
pub struct MenuLu {
    pub language: String,
    pub pgcs: Vec<PgcEntry>,
}

/// Audio stream attributes.
#[derive(Clone, Debug, Default)]
pub struct AudioAttr {
    /// 0 AC-3, 2 MPEG-1, 3 MPEG-2 ext, 4 LPCM, 6 DTS.
    pub coding: u8,
    pub channels: u8,
    pub language: String,
}

impl AudioAttr {
    fn parse(b: &[u8]) -> AudioAttr {
        let lang = if u8_at(b, 0) & 0x0C == 0x04 { String::from_utf8_lossy(slice(b, 2, 2)).trim_matches('\0').to_string() } else { String::new() };
        AudioAttr { coding: u8_at(b, 0) >> 5, channels: (u8_at(b, 1) & 7) + 1, language: lang }
    }

    pub fn label(&self) -> String {
        let codec = match self.coding {
            0 => "AC-3",
            2 | 3 => "MPEG",
            4 => "LPCM",
            6 => "DTS",
            _ => "audio",
        };
        let lang = if self.language.is_empty() { String::new() } else { format!(" ({})", self.language) };
        format!("{codec} {} ch{lang}", self.channels)
    }
}

/// Video attributes (16 bits).
#[derive(Clone, Copy, Debug, Default)]
pub struct VideoAttr(pub u16);

impl VideoAttr {
    pub fn pal(&self) -> bool {
        (self.0 >> 12) & 3 == 1
    }
    /// 16:9 (else 4:3).
    pub fn wide(&self) -> bool {
        (self.0 >> 10) & 3 == 3
    }
}

/// An IFO file: the VMG or a VTS.
#[derive(Clone, Debug, Default)]
pub struct Ifo {
    pub is_vmg: bool,
    /// VMG: first play program chain.
    pub first_play: Option<Pgc>,
    /// VMG: titles.
    pub titles: Vec<TitleEntry>,
    pub title_sets: u16,
    /// VTS: per title (VTS_TTN), its chapters as (PGCN, PGN).
    pub ptt: Vec<Vec<(u16, u16)>>,
    /// VTS: title program chains.
    pub pgcs: Vec<PgcEntry>,
    /// Menus (VMGM or VTSM), per language.
    pub menus: Vec<MenuLu>,
    pub menu_video: VideoAttr,
    pub video: VideoAttr,
    pub audio: Vec<AudioAttr>,
    pub menu_audio: Vec<AudioAttr>,
    pub subpictures: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct IfoError(pub String);

fn pgc_table(b: &[u8], start: usize) -> Vec<PgcEntry> {
    let n = be16(b, start) as usize;
    (0..n.min(1000))
        .map(|i| {
            let e = start + 8 + 8 * i;
            let flags = u8_at(b, e);
            let pgc = Pgc::parse(slice(b, start + be32(b, e + 4) as usize, usize::MAX));
            PgcEntry { entry: flags & 0x80 != 0, id: flags & 0x7F, pgc }
        })
        .collect()
}

fn menu_table(b: &[u8], sector: u32) -> Vec<MenuLu> {
    if sector == 0 {
        return Vec::new();
    }
    let start = sector as usize * SECTOR;
    let n = be16(b, start) as usize;
    (0..n.min(100))
        .map(|i| {
            let e = start + 8 + 8 * i;
            let language = String::from_utf8_lossy(slice(b, e, 2)).trim_matches('\0').to_string();
            let lu = start + be32(b, e + 4) as usize;
            let pgcs = pgc_table(b, lu).into_iter().map(|mut p| {
                p.id &= 0x0F;
                p
            });
            MenuLu { language, pgcs: pgcs.collect() }
        })
        .collect()
}

impl Ifo {
    pub fn parse(b: &[u8]) -> Result<Ifo, IfoError> {
        let magic = slice(b, 0, 12);
        let is_vmg = magic == b"DVDVIDEO-VMG";
        if !is_vmg && magic != b"DVDVIDEO-VTS" {
            return Err(IfoError("not a DVD-Video IFO file".into()));
        }
        let mut ifo = Ifo { is_vmg, ..Default::default() };
        let audio = |o: usize| -> Vec<AudioAttr> { (0..(be16(b, o) as usize).min(8)).map(|i| AudioAttr::parse(slice(b, o + 2 + 8 * i, 8))).collect() };
        if is_vmg {
            ifo.title_sets = be16(b, 0x3E);
            let fp = be32(b, 0x84) as usize;
            if fp != 0 {
                ifo.first_play = Some(Pgc::parse(slice(b, fp, usize::MAX)));
            }
            let tt = be32(b, 0xC4) as usize * SECTOR;
            if tt != 0 {
                let n = be16(b, tt) as usize;
                ifo.titles = (0..n.min(99))
                    .map(|i| {
                        let e = tt + 8 + 12 * i;
                        TitleEntry { angles: u8_at(b, e + 1), chapters: be16(b, e + 2), vts: u8_at(b, e + 6), vts_ttn: u8_at(b, e + 7) }
                    })
                    .collect();
            }
            ifo.menus = menu_table(b, be32(b, 0xC8));
            ifo.menu_video = VideoAttr(be16(b, 0x100));
            ifo.menu_audio = audio(0x102);
        } else {
            let ptt = be32(b, 0xC8) as usize * SECTOR;
            if ptt != 0 {
                let n = be16(b, ptt) as usize;
                let end = ptt + be32(b, ptt + 4) as usize + 1;
                let offs: Vec<usize> = (0..n.min(99)).map(|i| ptt + be32(b, ptt + 8 + 4 * i) as usize).collect();
                ifo.ptt = offs
                    .iter()
                    .enumerate()
                    .map(|(i, &o)| {
                        let stop = offs.get(i + 1).copied().unwrap_or(end).max(o);
                        (0..(stop - o) / 4).map(|k| (be16(b, o + 4 * k), be16(b, o + 4 * k + 2))).collect()
                    })
                    .collect();
            }
            let pgcit = be32(b, 0xCC) as usize * SECTOR;
            if pgcit != 0 {
                ifo.pgcs = pgc_table(b, pgcit);
            }
            ifo.menus = menu_table(b, be32(b, 0xD0));
            ifo.menu_video = VideoAttr(be16(b, 0x100));
            ifo.menu_audio = audio(0x102);
            ifo.video = VideoAttr(be16(b, 0x200));
            ifo.audio = audio(0x202);
            let nsp = (be16(b, 0x254) as usize).min(32);
            ifo.subpictures = (0..nsp)
                .map(|i| {
                    let o = 0x256 + 6 * i;
                    if u8_at(b, o) & 0x03 == 1 { String::from_utf8_lossy(slice(b, o + 2, 2)).trim_matches('\0').to_string() } else { String::new() }
                })
                .collect();
        }
        Ok(ifo)
    }

    /// Menu program chains of the first language unit (Lantern does not choose by language).
    pub fn menu_pgcs(&self) -> &[PgcEntry] {
        self.menus.first().map_or(&[], |m| &m.pgcs)
    }

    /// The entry menu PGC number (1-based) of type `menu` (2 title, 3 root, ...).
    pub fn menu_pgcn(&self, menu: u8) -> Option<usize> {
        self.menu_pgcs().iter().position(|p| p.entry && p.id == menu).map(|i| i + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcd_times() {
        assert_eq!(bcd_frames(&[0x00, 0x01, 0x02, 0x40 | 0x10]), (60 * 25 + 2 * 25 + 10, 25));
        assert_eq!(bcd_frames(&[0x01, 0x00, 0x00, 0xC0 | 0x29]), (3600 * 30 + 29, 30));
    }
}
