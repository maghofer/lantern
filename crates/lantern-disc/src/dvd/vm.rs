//! The DVD-Video navigation machine: registers, the 8-byte commands of program chains and buttons,
//! and the domains (first play, VMG menus, title set menus, titles) with call and resume.
//!
//! Command encoding from dvd.sourceforge.net/dvdinfo/vmi.html; register meanings from sprm.html.
//! [`DvdNav`] turns user actions and playback progress into "play this program chain from that
//! frame", "hold here" or "show these buttons"; it does I/O (reads IFO-described VOB sectors for
//! start times, buttons and subpictures), so run it off the UI thread.

use std::sync::Arc;
use std::time::Instant;

use super::ifo::{Command, Pgc};
use super::nav::{self, Highlight, MenuData};
use super::spu::{self, SubPicture};
use super::{Domain, Dvd};
use crate::util::be16;
use crate::{DiscError, Dir, Outcome, Overlay, Title};

/// General and system parameter registers.
#[derive(Clone, Debug)]
pub struct Registers {
    pub gprm: [u16; 16],
    /// GPRMs in counter mode: (value, when it was set).
    counter: [Option<(u16, Instant)>; 16],
    pub sprm: [u16; 24],
    rng: u32,
}

impl Default for Registers {
    fn default() -> Registers {
        let mut sprm = [0u16; 24];
        sprm[0] = u16::from_be_bytes(*b"en"); // menu language
        sprm[1] = 0; // audio stream
        sprm[2] = 62; // subpicture: none
        sprm[3] = 1; // angle
        sprm[4] = 1;
        sprm[5] = 1;
        sprm[6] = 1;
        sprm[7] = 1;
        sprm[8] = 1 << 10; // highlighted button 1
        sprm[13] = 15; // parental level: none
        sprm[14] = 0x0100; // 4:3 preferred? 0 = 4:3; normal mode
        sprm[15] = 0x7CFC; // audio capabilities (all decoders)
        sprm[16] = 0xFFFF;
        sprm[18] = 0xFFFF;
        sprm[20] = 0xFF; // all regions
        Registers { gprm: [0; 16], counter: [None; 16], sprm, rng: 0x1234_5678 }
    }
}

impl Registers {
    fn gprm(&self, i: usize) -> u16 {
        match self.counter[i] {
            Some((v, t)) => v.wrapping_add(t.elapsed().as_secs() as u16),
            None => self.gprm[i],
        }
    }

    fn set_gprm(&mut self, i: usize, v: u16) {
        self.gprm[i] = v;
        if let Some(c) = &mut self.counter[i] {
            *c = (v, Instant::now());
        }
    }

    /// A register by its 8-bit code: 0x00-0x0F GPRM, 0x80-0x97 SPRM.
    pub fn reg(&self, code: u8) -> u16 {
        if code & 0x80 != 0 { self.sprm.get((code & 0x1F) as usize).copied().unwrap_or(0) } else { self.gprm((code & 0x0F) as usize) }
    }

    fn random(&mut self) -> u16 {
        // xorshift: any sequence will do for menus' "random".
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        (self.rng >> 8) as u16
    }

    /// Selected button (1-based).
    pub fn button(&self) -> u8 {
        (self.sprm[8] >> 10) as u8
    }
}

fn compare(op: u8, a: u16, b: u16) -> bool {
    match op {
        1 => a & b != 0,
        2 => a == b,
        3 => a != b,
        4 => a >= b,
        5 => a > b,
        6 => a <= b,
        7 => a < b,
        _ => true,
    }
}

/// Where a command sends playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    TopCell,
    NextCell,
    PrevCell,
    TopPg,
    NextPg,
    PrevPg,
    TopPgc,
    NextPgc,
    PrevPgc,
    GoUpPgc,
    TailPgc,
    Resume,
    Pgcn(u16),
    Pttn(u16),
    Pgn(u8),
    Cn(u8),
    Exit,
    JumpTt(u8),
    JumpVtsTt(u8),
    JumpVtsPtt(u8, u16),
    /// JumpSS / CallSS targets; CallSS carries a resume cell (0: the current one).
    FirstPlay { call: Option<u8> },
    VmgmMenu { menu: u8, call: Option<u8> },
    VtsmMenu { vts: u8, ttn: u8, menu: u8, call: Option<u8> },
    VmgmPgcn { pgcn: u16, call: Option<u8> },
}

/// What one command does to the flow of its command list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Next,
    Goto(u8),
    Break,
    /// Link, and the button to highlight there (0: unchanged).
    Link(Link, u8),
}

fn subset_link(code: u8) -> Option<Link> {
    Some(match code {
        0x01 => Link::TopCell,
        0x02 => Link::NextCell,
        0x03 => Link::PrevCell,
        0x05 => Link::TopPg,
        0x06 => Link::NextPg,
        0x07 => Link::PrevPg,
        0x09 => Link::TopPgc,
        0x0A => Link::NextPgc,
        0x0B => Link::PrevPgc,
        0x0C => Link::GoUpPgc,
        0x0D => Link::TailPgc,
        0x10 => Link::Resume,
        _ => return None,
    })
}

/// The link group of type 1 (and types 2 and 3 with a link): `cmd` with bytes 6-7.
fn link_group(cmd: u8, b6: u8, b7: u8) -> Flow {
    let hl = b6 >> 2;
    match cmd {
        1 => subset_link(b7 & 0x1F).map_or(Flow::Next, |l| Flow::Link(l, hl)),
        4 => Flow::Link(Link::Pgcn(be16(&[b6, b7], 0) & 0x7FFF), 0),
        5 => Flow::Link(Link::Pttn(((b6 as u16 & 3) << 8) | b7 as u16), hl),
        6 => Flow::Link(Link::Pgn(b7), hl),
        7 => Flow::Link(Link::Cn(b7), hl),
        _ => Flow::Next,
    }
}

impl Registers {
    /// `dst op= src` on GPRM `dst`; `src_reg` is the source register for a swap.
    fn set(&mut self, op: u8, dst: usize, src: u16, src_reg: Option<u8>) {
        let d = self.gprm(dst);
        let v = match op {
            1 => src,
            2 => {
                if let Some(r) = src_reg.filter(|r| r & 0x80 == 0) {
                    self.set_gprm((r & 0x0F) as usize, d);
                }
                src
            }
            3 => d.saturating_add(src),
            4 => d.saturating_sub(src),
            5 => d.saturating_mul(src),
            6 => d.checked_div(src).unwrap_or(0xFFFF),
            7 => d.checked_rem(src).unwrap_or(0xFFFF),
            8 => {
                if src == 0 {
                    0
                } else {
                    1 + self.random() % src
                }
            }
            9 => d & src,
            10 => d | src,
            11 => d ^ src,
            _ => return,
        };
        self.set_gprm(dst, v);
    }

    /// Run one command.
    pub fn exec(&mut self, c: &Command) -> Flow {
        let b = c;
        let cmp_op = (b[1] >> 4) & 7;
        let cmp_imm = b[1] & 0x80 != 0;
        let direct = b[0] & 0x10 != 0;
        let cmd = b[1] & 0x0F;
        // Compare, version 1 (types 0, 1 link group): cr1 byte 3, cr2 byte 5 or #cval bytes 4-5.
        let cond_v1 = || compare(cmp_op, self.reg(b[3]), if cmp_imm { be16(b, 4) } else { self.reg(b[5]) });
        match b[0] >> 5 {
            0 => {
                if !cond_v1() {
                    return Flow::Next;
                }
                match cmd {
                    1 | 3 => Flow::Goto(b[7]),
                    2 => Flow::Break,
                    _ => Flow::Next,
                }
            }
            1 if !direct => {
                if !cond_v1() {
                    return Flow::Next;
                }
                link_group(cmd, b[6], b[7])
            }
            1 => {
                // Jump/Call: compare cr1 byte 6 with cr2 byte 7.
                if !compare(cmp_op, self.reg(b[6]), self.reg(b[7])) {
                    return Flow::Next;
                }
                let sel = b[5] >> 6;
                let menu = b[5] & 0x0F;
                let pgcn = be16(b, 2) & 0x7FFF;
                let l = match cmd {
                    1 => Link::Exit,
                    2 => Link::JumpTt(b[5]),
                    3 => Link::JumpVtsTt(b[5]),
                    5 => Link::JumpVtsPtt(b[5], ((b[2] as u16 & 3) << 8) | b[3] as u16),
                    6 => match sel {
                        0 => Link::FirstPlay { call: None },
                        1 => Link::VmgmMenu { menu, call: None },
                        2 => Link::VtsmMenu { vts: b[4], ttn: b[3], menu, call: None },
                        _ => Link::VmgmPgcn { pgcn, call: None },
                    },
                    8 => {
                        let call = Some(b[4]);
                        match sel {
                            0 => Link::FirstPlay { call },
                            1 => Link::VmgmMenu { menu, call },
                            2 => Link::VtsmMenu { vts: 0, ttn: 0, menu, call },
                            _ => Link::VmgmPgcn { pgcn, call },
                        }
                    }
                    _ => return Flow::Next,
                };
                Flow::Link(l, 0)
            }
            2 => {
                if cmp_op != 0 && !compare(cmp_op, self.reg(b[6]), self.reg(b[7])) {
                    return Flow::Next;
                }
                match b[0] & 0x0F {
                    1 => {
                        for (byte, sprm) in [(b[3], 1usize), (b[4], 2), (b[5], 3)] {
                            if byte & 0x80 != 0 {
                                self.sprm[sprm] = if direct { (byte & 0x7F) as u16 } else { self.gprm((byte & 0x0F) as usize) };
                            }
                        }
                    }
                    2 => {
                        self.sprm[9] = if direct { be16(b, 2) } else { self.reg(b[3]) };
                        self.sprm[10] = be16(b, 4);
                    }
                    3 => {
                        let v = if direct { be16(b, 2) } else { self.reg(b[3]) };
                        let dst = (b[5] & 0x0F) as usize;
                        self.counter[dst] = (b[5] & 0x80 != 0).then(|| (v, Instant::now()));
                        self.gprm[dst] = v;
                    }
                    4 => self.sprm[11] = if direct { be16(b, 4) } else { self.gprm((b[5] & 0x0F) as usize) },
                    6 => self.sprm[8] = if direct { be16(b, 4) } else { self.gprm((b[5] & 0x0F) as usize) },
                    _ => {}
                }
                if cmp_op == 0 { link_group(cmd, b[6], b[7]) } else { Flow::Next }
            }
            3 => {
                let op = b[0] & 0x0F;
                let dst = (b[3] & 0x0F) as usize;
                if cmp_op != 0 && !compare(cmp_op, self.reg(b[2]), if cmp_imm { be16(b, 6) } else { self.reg(b[7]) }) {
                    return Flow::Next;
                }
                let (src, src_reg) = if direct { (be16(b, 4), None) } else { (self.reg(b[5]), Some(b[5])) };
                self.set(op, dst, src, src_reg);
                if cmp_op == 0 { link_group(cmd, b[6], b[7]) } else { Flow::Next }
            }
            4 => {
                let op = b[0] & 0x0F;
                let scr = (b[1] & 0x0F) as usize;
                let (src, src_reg) = if direct { (be16(b, 2), None) } else { (self.reg(b[3]), Some(b[3])) };
                self.set(op, scr, src, src_reg);
                let other = if cmp_imm { be16(b, 4) } else { self.reg(b[5]) };
                if compare(cmp_op, self.gprm(scr), other) { link_group(1, b[6], b[7]) } else { Flow::Next }
            }
            t @ (5 | 6) => {
                let op = b[0] & 0x0F;
                let sr1 = (b[1] & 0x0F) as usize;
                let (src, src_reg, cr1, other) = if direct {
                    (be16(b, 2), None, b[4], self.reg(b[5]))
                } else {
                    (self.reg(b[2]), Some(b[2]), b[3], if cmp_imm { be16(b, 4) } else { self.reg(b[5]) })
                };
                let cond = compare(cmp_op, self.reg(cr1), other);
                if cond {
                    self.set(op, sr1, src, src_reg);
                }
                if cond || t == 6 { link_group(1, b[6], b[7]) } else { Flow::Next }
            }
            _ => Flow::Next,
        }
    }

    /// Run a command list (pre or post commands) until it links, breaks or ends.
    pub fn run(&mut self, cmds: &[Command]) -> Option<(Link, u8)> {
        let mut i = 0;
        let mut steps = 0;
        while i < cmds.len() && steps < 10_000 {
            steps += 1;
            match self.exec(&cmds[i]) {
                Flow::Next => i += 1,
                Flow::Goto(line) => i = (line as usize).saturating_sub(1),
                Flow::Break => return None,
                Flow::Link(l, hl) => return Some((l, hl)),
            }
        }
        None
    }
}

/// A program chain being played: the movie the app shows, and where its cells are.
#[derive(Clone)]
pub struct Playing {
    pub domain: Domain,
    pub pgcn: usize,
    /// The whole program chain as a movie (cells from the first on).
    pub title: Arc<Title>,
    /// Per cell (1-based cell number), its first frame and frame count in `title`; angle cells
    /// that are not played have none.
    pub cells: Vec<Option<(usize, usize)>>,
    /// The palette for subpictures.
    pub palette: [[u8; 3]; 16],
}

impl Playing {
    /// Same program chain (the movie need not be reopened)?
    pub fn same(&self, other: &Playing) -> bool {
        self.domain == other.domain && self.pgcn == other.pgcn
    }

    /// The cell (1-based) holding `frame`.
    pub fn cell_at(&self, frame: usize) -> usize {
        let mut best = 1;
        for (i, c) in self.cells.iter().enumerate() {
            if let Some((start, _)) = c
                && *start <= frame
            {
                best = i + 1;
            }
        }
        best
    }
}

/// Menu buttons of the current cell, with their subpicture.
#[derive(Clone, Debug, Default)]
pub struct Buttons {
    pub highlight: Highlight,
    pub spu: Option<SubPicture>,
    pub palette: [[u8; 3]; 16],
}

/// Saved by CallSS, used by RSM.
#[derive(Clone, Copy, Debug)]
struct Resume {
    vts: u8,
    pgcn: usize,
    cell: usize,
    sprm: [u16; 5],
}

/// A DVD being navigated like a player does.
pub struct DvdNav {
    pub dvd: Arc<Dvd>,
    pub regs: Registers,
    playing: Option<Playing>,
    /// Current cell (1-based) in `playing`.
    cell: usize,
    vts: u8,
    resume: Option<Resume>,
    buttons: Option<Buttons>,
    /// Button being activated (shown in its action colours).
    activated: bool,
    /// Where the current playback run stops.
    until: usize,
}

/// Bytes read at most from a cell for its buttons and subpictures.
const MENU_READ: u64 = 4 << 20;

impl DvdNav {
    pub fn new(dvd: Arc<Dvd>) -> DvdNav {
        DvdNav { dvd, regs: Registers::default(), playing: None, cell: 1, vts: 1, resume: None, buttons: None, activated: false, until: 0 }
    }

    pub fn playing(&self) -> Option<&Playing> {
        self.playing.as_ref()
    }

    /// The buttons on screen, if any.
    pub fn buttons(&self) -> Option<&Buttons> {
        self.buttons.as_ref()
    }

    /// The highlighted button (1-based), if buttons are shown.
    pub fn selected(&self) -> Option<u8> {
        let b = self.buttons.as_ref()?;
        let n = b.highlight.buttons.len() as u8;
        (n > 0).then(|| self.regs.button().clamp(1, n))
    }

    pub fn activated(&self) -> bool {
        self.activated
    }

    /// A short description of where playback is, for the UI.
    pub fn location(&self) -> String {
        match &self.playing {
            None => "stopped".into(),
            Some(p) => match p.domain {
                Domain::FirstPlay => "first play".into(),
                Domain::Vmgm => format!("main menu (PGC {})", p.pgcn),
                Domain::Vtsm(n) => format!("title set {n} menu (PGC {})", p.pgcn),
                Domain::Title(_) => format!("title {} (PGC {}, cell {})", self.regs.sprm[4], p.pgcn, self.cell),
            },
        }
    }

    /// Start: the first play program chain (or the first title if the disc has none).
    pub fn start(&mut self) -> Result<Outcome, DiscError> {
        if self.dvd.vmg.first_play.is_some() {
            self.link(Link::FirstPlay { call: None }, 0)
        } else {
            self.link(Link::JumpTt(1), 0)
        }
    }

    /// Open a menu: the title menu (VMGM) or the root menu of the current title set.
    pub fn menu(&mut self, root: bool) -> Result<Outcome, DiscError> {
        let call = matches!(self.playing.as_ref().map(|p| p.domain), Some(Domain::Title(_))).then_some(0);
        if root && self.dvd.ifo(Domain::Vtsm(self.vts)).is_some_and(|i| i.menu_pgcn(3).is_some()) {
            self.link(Link::VtsmMenu { vts: self.vts, ttn: 0, menu: 3, call }, 0)
        } else {
            self.link(Link::VmgmMenu { menu: 2, call }, 0)
        }
    }

    /// Play title `ttn` (1-based) from its start.
    pub fn play_title(&mut self, ttn: u8) -> Result<Outcome, DiscError> {
        self.link(Link::JumpTt(ttn), 0)
    }

    /// Move the highlight.
    pub fn select(&mut self, dir: Dir) -> Result<Outcome, DiscError> {
        let (Some(b), Some(cur)) = (&self.buttons, self.selected()) else { return Ok(Outcome::Nothing) };
        let btn = &b.highlight.buttons[cur as usize - 1];
        let to = match dir {
            Dir::Up => btn.up,
            Dir::Down => btn.down,
            Dir::Left => btn.left,
            Dir::Right => btn.right,
        };
        self.select_button(to)
    }

    /// Highlight button `n` (1-based); buttons with auto action activate at once.
    pub fn select_button(&mut self, n: u8) -> Result<Outcome, DiscError> {
        let Some(b) = &self.buttons else { return Ok(Outcome::Nothing) };
        if n == 0 || n as usize > b.highlight.buttons.len() || Some(n) == self.selected() {
            return Ok(Outcome::Nothing);
        }
        self.regs.sprm[8] = (n as u16) << 10;
        self.activated = false;
        if b.highlight.buttons[n as usize - 1].auto_action {
            return self.activate();
        }
        Ok(Outcome::Highlight)
    }

    /// The button at picture position (x, y).
    pub fn button_at(&self, x: f32, y: f32) -> Option<u8> {
        let b = self.buttons.as_ref()?;
        b.highlight
            .buttons
            .iter()
            .position(|k| x >= k.x0 as f32 && x <= k.x1 as f32 + 1.0 && y >= k.y0 as f32 && y <= k.y1 as f32 + 1.0)
            .map(|i| i as u8 + 1)
    }

    /// Run the highlighted button's command.
    pub fn activate(&mut self) -> Result<Outcome, DiscError> {
        let Some(n) = self.selected() else { return Ok(Outcome::Nothing) };
        let cmd = self.buttons.as_ref().map(|b| b.highlight.buttons[n as usize - 1].command).unwrap_or_default();
        self.activated = true;
        match self.regs.exec(&cmd) {
            Flow::Link(l, hl) => self.link(l, hl),
            // A button that only sets registers: its highlight may have moved.
            _ => Ok(Outcome::Highlight),
        }
    }

    /// The overlay for the buttons as they are now (selected or activated colours), in picture
    /// coordinates.
    pub fn overlay(&self) -> Option<Overlay> {
        let b = self.buttons.as_ref()?;
        let sp = b.spu.as_ref()?;
        let sel = self.selected().map(|n| &b.highlight.buttons[n as usize - 1]);
        let button = sel.filter(|k| (1..=3).contains(&k.color)).map(|k| {
            let s = &b.highlight.schemes[k.color as usize - 1];
            let (c, a) = if self.activated { (s.action_color, s.action_contrast) } else { (s.select_color, s.select_contrast) };
            ((k.x0, k.x1, k.y0, k.y1), c, a)
        });
        Some(spu::render(sp, &b.palette, button))
    }

    /// Playback reached the frame given as `until`.
    pub fn reached(&mut self) -> Result<Outcome, DiscError> {
        self.cell_end()
    }

    /// A still (cell or program chain) is over.
    pub fn still_over(&mut self) -> Result<Outcome, DiscError> {
        self.after_still()
    }

    /// The user moved to `frame` in the current program chain: the cell there becomes current.
    pub fn seeked(&mut self, frame: usize) -> Result<Outcome, DiscError> {
        let Some(p) = &self.playing else { return Ok(Outcome::Nothing) };
        let cell = p.cell_at(frame);
        if cell != self.cell {
            self.cell = cell;
            self.load_buttons()?;
        }
        self.until = self.stop_frame();
        Ok(Outcome::Play { from: frame, until: self.until })
    }

    fn pgc(&self) -> Option<&Pgc> {
        let p = self.playing.as_ref()?;
        self.dvd.pgc(p.domain, p.pgcn)
    }

    /// Where playback has to stop in the current cell: its last frame if anything happens there
    /// (a still, a cell command, the end of the chain); else the stop of the next cell.
    fn stop_frame(&self) -> usize {
        let (Some(p), Some(pgc)) = (&self.playing, self.pgc()) else { return 0 };
        let mut c = self.cell;
        loop {
            let Some((start, frames)) = p.cells.get(c - 1).copied().flatten() else {
                c += 1;
                if c > p.cells.len() {
                    return p.title.frames().saturating_sub(1);
                }
                continue;
            };
            let cell = &pgc.cells[c - 1];
            let last = start + frames.max(1) - 1;
            if cell.still != 0 || cell.command != 0 || c >= p.cells.len() {
                return last;
            }
            c += 1;
        }
    }

    /// Enter program chain `pgcn` of `domain`: run its pre commands, then play from `cell`.
    fn enter_pgc(&mut self, domain: Domain, pgcn: usize, cell: usize, run_pre: bool) -> Result<Outcome, DiscError> {
        let pgc = self.dvd.pgc(domain, pgcn).ok_or_else(|| DiscError::Format(format!("no program chain {pgcn} in {domain:?}")))?.clone();
        if let Domain::Title(_) = domain {
            self.regs.sprm[6] = pgcn as u16;
        }
        if run_pre && let Some((l, hl)) = self.regs.run(&pgc.pre) {
            return self.link(l, hl);
        }
        if pgc.cells.is_empty() {
            // A chain of commands only: its post commands decide.
            self.playing = None;
            return self.post(&pgc);
        }
        let same = self.playing.as_ref().is_some_and(|p| p.domain == domain && p.pgcn == pgcn);
        if !same {
            let name = match domain {
                Domain::Title(_) => format!("Title {}", self.regs.sprm[4]),
                _ => "Menu".into(),
            };
            let title = Arc::new(self.dvd.pgc_title(domain, pgcn, 0, name)?);
            let mut cells = Vec::with_capacity(pgc.cells.len());
            let mut at = 0;
            for c in &pgc.cells {
                if c.block_type == 1 && c.block_mode >= 2 {
                    cells.push(None);
                } else {
                    cells.push(Some((at, c.frames)));
                    at += c.frames;
                }
            }
            self.playing = Some(Playing { domain, pgcn, title, cells, palette: pgc.palette });
        }
        self.play_cell(cell.clamp(1, pgc.cells.len()))
    }

    fn play_cell(&mut self, cell: usize) -> Result<Outcome, DiscError> {
        self.cell = cell;
        self.activated = false;
        if let Domain::Title(_) = self.playing.as_ref().map_or(Domain::Vmgm, |p| p.domain)
            && let Some(pgc) = self.pgc()
        {
            self.regs.sprm[7] = self.ptt_of(pgc.program_of(cell)) as u16;
        }
        self.load_buttons()?;
        self.until = self.stop_frame();
        let from = self.playing.as_ref().and_then(|p| p.cells.get(cell - 1).copied().flatten()).map_or(0, |c| c.0);
        Ok(Outcome::Play { from, until: self.until })
    }

    /// The chapter (PTT) number of program `pgn` of the current title chain.
    fn ptt_of(&self, pgn: usize) -> usize {
        let Some(p) = &self.playing else { return 1 };
        let Domain::Title(vts) = p.domain else { return 1 };
        let ttn = self.regs.sprm[5] as usize;
        let ptts = self.dvd.ifo(Domain::Title(vts)).and_then(|i| i.ptt.get(ttn.wrapping_sub(1)));
        ptts.and_then(|t| t.iter().rposition(|&(pg, pn)| pg as usize == p.pgcn && pn as usize <= pgn)).map_or(1, |i| i + 1)
    }

    /// Read the current cell's buttons and subpicture (if it has any).
    fn load_buttons(&mut self) -> Result<(), DiscError> {
        self.buttons = None;
        let (Some(p), Some(pgc)) = (self.playing.clone(), self.pgc().cloned()) else { return Ok(()) };
        let Some(c) = pgc.cells.get(self.cell - 1) else { return Ok(()) };
        let vobs = self.dvd.vobs(p.domain)?;
        let start = c.first_sector as u64 * 2048;
        let len = (c.last_sector.saturating_sub(c.first_sector) as u64 + 1) * 2048;
        let src = crate::fs::Concat::new(vec![crate::fs::Part { source: vobs, start, len: len.min(MENU_READ) }], String::new());
        // Title cells rarely have buttons: look at their first NAV pack only.
        let first = nav::menu_data(&src, if matches!(p.domain, Domain::Title(_)) { 2048 } else { 0 });
        if first.highlight.is_none() && matches!(p.domain, Domain::Title(_)) {
            return Ok(());
        }
        let MenuData { highlight, spus } = nav::menu_data(&src, MENU_READ);
        let Some(highlight) = highlight.filter(|h| !h.buttons.is_empty()) else { return Ok(()) };
        // The subpicture stream for buttons: SPRM 2's stream through the chain's control table
        // (4:3 entry), else the first one found.
        let logical = (self.regs.sprm[2] & 0x1F) as usize;
        let physical = pgc.subpicture.get(logical).copied().flatten().map(|s| s[0]);
        let unit = spus.iter().find(|s| Some(s.0) == physical).or(spus.first());
        let spu = unit.and_then(|u| spu::decode(&u.1));
        if highlight.force_select != 0 {
            self.regs.sprm[8] = (highlight.force_select as u16) << 10;
        }
        self.buttons = Some(Buttons { highlight, spu, palette: pgc.palette });
        Ok(())
    }

    fn cell_end(&mut self) -> Result<Outcome, DiscError> {
        let Some(pgc) = self.pgc().cloned() else { return Ok(Outcome::Stopped) };
        // The stop may lie past cells without anything to do: the cell playing now is the one at
        // the stop frame.
        if let Some(p) = &self.playing {
            self.cell = p.cell_at(self.until);
        }
        let cell = &pgc.cells[self.cell - 1];
        match cell.still {
            0 => self.after_still(),
            255 => Ok(Outcome::Still(None)),
            s => Ok(Outcome::Still(Some(s as u16))),
        }
    }

    /// After a cell's still: its command, then the next cell or the chain's end.
    fn after_still(&mut self) -> Result<Outcome, DiscError> {
        let Some(pgc) = self.pgc().cloned() else { return Ok(Outcome::Stopped) };
        if self.cell > pgc.cells.len() {
            // The chain's own still is over.
            return self.post(&pgc);
        }
        let cell = &pgc.cells[self.cell - 1];
        if cell.command != 0
            && let Some(cmd) = pgc.cell_commands.get(cell.command as usize - 1)
            && let Flow::Link(l, hl) = self.regs.exec(cmd)
        {
            return self.link(l, hl);
        }
        if self.cell < pgc.cells.len() {
            return self.play_cell(self.cell + 1);
        }
        // End of the chain: its still, then the post commands.
        self.cell = pgc.cells.len() + 1;
        match pgc.still {
            0 => self.post(&pgc),
            255 => Ok(Outcome::Still(None)),
            s => Ok(Outcome::Still(Some(s as u16))),
        }
    }

    fn post(&mut self, pgc: &Pgc) -> Result<Outcome, DiscError> {
        if let Some((l, hl)) = self.regs.run(&pgc.post) {
            return self.link(l, hl);
        }
        if pgc.next != 0 {
            return self.link(Link::NextPgc, 0);
        }
        self.playing = None;
        self.buttons = None;
        Ok(Outcome::Stopped)
    }

    /// The global title number of (title set, title in set).
    fn ttn_of(&self, vts: u8, vts_ttn: u8) -> u16 {
        self.dvd.vmg.titles.iter().position(|t| t.vts == vts && t.vts_ttn == vts_ttn).map_or(1, |i| i as u16 + 1)
    }

    /// Follow a link (with a guard against chains that link forever without playing).
    fn link(&mut self, mut l: Link, mut hl: u8) -> Result<Outcome, DiscError> {
        for _ in 0..256 {
            if hl != 0 {
                self.regs.sprm[8] = (hl as u16) << 10;
            }
            match self.link_once(l)? {
                Step::Done(o) => return Ok(o),
                Step::Then(next, h) => {
                    l = next;
                    hl = h;
                }
            }
        }
        Err(DiscError::Format("the disc's commands loop without playing anything".into()))
    }

    fn save_resume(&mut self, rsm_cell: u8) {
        if let Some(p) = &self.playing
            && let Domain::Title(vts) = p.domain
        {
            let cell = if rsm_cell == 0 { self.cell } else { rsm_cell as usize };
            let mut sprm = [0u16; 5];
            sprm.copy_from_slice(&self.regs.sprm[4..9]);
            self.resume = Some(Resume { vts, pgcn: p.pgcn, cell, sprm });
        }
    }

    fn link_once(&mut self, l: Link) -> Result<Step, DiscError> {
        let cur = self.playing.as_ref().map(|p| (p.domain, p.pgcn));
        let pgc = self.pgc().cloned();
        let done = |o| Ok(Step::Done(o));
        match l {
            Link::TopCell => done(self.play_cell(self.cell.max(1))?),
            Link::NextCell => match &pgc {
                Some(p) if self.cell < p.cells.len() => done(self.play_cell(self.cell + 1)?),
                Some(p) => done(self.post(&p.clone())?),
                None => done(Outcome::Stopped),
            },
            Link::PrevCell => done(self.play_cell(self.cell.saturating_sub(1).max(1))?),
            Link::TopPg | Link::NextPg | Link::PrevPg => {
                let Some(p) = &pgc else { return done(Outcome::Stopped) };
                let pg = p.program_of(self.cell);
                let to = match l {
                    Link::TopPg => pg,
                    Link::NextPg => pg + 1,
                    _ => pg.saturating_sub(1).max(1),
                };
                match p.programs.get(to - 1) {
                    Some(&c) => done(self.play_cell(c as usize)?),
                    None => done(self.post(&p.clone())?),
                }
            }
            Link::TopPgc => {
                let (d, n) = cur.ok_or_else(|| DiscError::Format("LinkTopPGC without a chain".into()))?;
                done(self.enter_pgc(d, n, 1, true)?)
            }
            Link::NextPgc | Link::PrevPgc | Link::GoUpPgc => {
                let (Some((d, _)), Some(p)) = (cur, &pgc) else { return done(Outcome::Stopped) };
                let to = match l {
                    Link::NextPgc => p.next,
                    Link::PrevPgc => p.prev,
                    _ => p.goup,
                };
                if to == 0 {
                    return done(Outcome::Nothing);
                }
                done(self.enter_pgc(d, to as usize, 1, true)?)
            }
            Link::TailPgc => match &pgc {
                Some(p) => {
                    self.cell = p.cells.len() + 1;
                    done(self.post(&p.clone())?)
                }
                None => done(Outcome::Stopped),
            },
            Link::Resume => {
                let Some(r) = self.resume.take() else {
                    // Nothing to resume: start the title the registers name.
                    return Ok(Step::Then(Link::JumpTt(self.regs.sprm[4].max(1) as u8), 0));
                };
                self.regs.sprm[4..9].copy_from_slice(&r.sprm);
                self.vts = r.vts;
                done(self.enter_pgc(Domain::Title(r.vts), r.pgcn, r.cell, false)?)
            }
            Link::Pgcn(n) => {
                let (d, _) = cur.unwrap_or((Domain::Vmgm, 0));
                done(self.enter_pgc(d, n as usize, 1, true)?)
            }
            Link::Pttn(n) => {
                let ttn = self.regs.sprm[5] as usize;
                let ptt = self.dvd.ifo(Domain::Title(self.vts)).and_then(|i| i.ptt.get(ttn.wrapping_sub(1))).and_then(|t| t.get((n as usize).wrapping_sub(1))).copied();
                match ptt {
                    Some((pgcn, pgn)) => self.enter_program(Domain::Title(self.vts), pgcn as usize, pgn as usize),
                    None => done(Outcome::Nothing),
                }
            }
            Link::Pgn(n) => match cur {
                Some((d, pgcn)) => self.enter_program(d, pgcn, n as usize),
                None => done(Outcome::Nothing),
            },
            Link::Cn(n) => done(self.play_cell(n.max(1) as usize)?),
            Link::Exit => {
                self.playing = None;
                self.buttons = None;
                done(Outcome::Stopped)
            }
            Link::JumpTt(ttn) => {
                let Some(t) = self.dvd.vmg.titles.get((ttn as usize).wrapping_sub(1)).cloned() else { return done(Outcome::Nothing) };
                self.vts = t.vts;
                self.regs.sprm[4] = ttn as u16;
                self.regs.sprm[5] = t.vts_ttn as u16;
                self.ptt_jump(1)
            }
            Link::JumpVtsTt(n) => {
                self.regs.sprm[5] = n as u16;
                self.regs.sprm[4] = self.ttn_of(self.vts, n);
                self.ptt_jump(1)
            }
            Link::JumpVtsPtt(n, pttn) => {
                self.regs.sprm[5] = n as u16;
                self.regs.sprm[4] = self.ttn_of(self.vts, n);
                self.ptt_jump(pttn as usize)
            }
            Link::FirstPlay { call } => {
                if let Some(c) = call {
                    self.save_resume(c);
                }
                done(self.enter_pgc(Domain::FirstPlay, 1, 1, true)?)
            }
            Link::VmgmMenu { menu, call } => {
                if let Some(c) = call {
                    self.save_resume(c);
                }
                match self.dvd.vmg.menu_pgcn(menu).or_else(|| (!self.dvd.vmg.menu_pgcs().is_empty()).then_some(1)) {
                    Some(n) => done(self.enter_pgc(Domain::Vmgm, n, 1, true)?),
                    None => done(Outcome::Nothing),
                }
            }
            Link::VtsmMenu { vts, ttn, menu, call } => {
                if let Some(c) = call {
                    self.save_resume(c);
                }
                if vts != 0 {
                    self.vts = vts;
                }
                if ttn != 0 {
                    self.regs.sprm[5] = ttn as u16;
                }
                let d = Domain::Vtsm(self.vts);
                match self.dvd.ifo(d).and_then(|i| i.menu_pgcn(menu).or_else(|| (!i.menu_pgcs().is_empty()).then_some(1))) {
                    Some(n) => done(self.enter_pgc(d, n, 1, true)?),
                    None => done(Outcome::Nothing),
                }
            }
            Link::VmgmPgcn { pgcn, call } => {
                if let Some(c) = call {
                    self.save_resume(c);
                }
                done(self.enter_pgc(Domain::Vmgm, pgcn as usize, 1, true)?)
            }
        }
    }

    /// Chapter `pttn` of the title in SPRM 5 of the current title set.
    fn ptt_jump(&mut self, pttn: usize) -> Result<Step, DiscError> {
        let ttn = self.regs.sprm[5] as usize;
        let ptt = self.dvd.ifo(Domain::Title(self.vts)).and_then(|i| i.ptt.get(ttn.wrapping_sub(1))).and_then(|t| t.get(pttn.wrapping_sub(1))).copied();
        let Some((pgcn, pgn)) = ptt else { return Ok(Step::Done(Outcome::Nothing)) };
        self.regs.sprm[7] = pttn as u16;
        self.enter_program(Domain::Title(self.vts), pgcn as usize, pgn as usize)
    }

    /// Program `pgn` of chain `pgcn`: from the chain's start (pre commands) if it is another chain.
    fn enter_program(&mut self, d: Domain, pgcn: usize, pgn: usize) -> Result<Step, DiscError> {
        let cell = self.dvd.pgc(d, pgcn).and_then(|p| p.programs.get(pgn.wrapping_sub(1)).copied()).unwrap_or(1).max(1) as usize;
        let same = self.playing.as_ref().is_some_and(|p| p.domain == d && p.pgcn == pgcn);
        if same {
            return Ok(Step::Done(self.play_cell(cell)?));
        }
        Ok(Step::Done(self.enter_pgc(d, pgcn, cell, true)?))
    }
}

enum Step {
    Done(Outcome),
    Then(Link, u8),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regs() -> Registers {
        Registers::default()
    }

    #[test]
    fn set_and_compare() {
        let mut r = regs();
        // g0 = 1024 (type 3, direct, mov): 71 00 00 00 04 00 00 00
        assert_eq!(r.exec(&[0x71, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00]), Flow::Next);
        assert_eq!(r.gprm[0], 1024);
        // g3 = g0 (type 3, register): 61 00 00 03 00 00 00 00
        r.exec(&[0x61, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(r.gprm[3], 1024);
        // g3 += 5
        r.exec(&[0x73, 0x00, 0x00, 0x03, 0x00, 0x05, 0x00, 0x00]);
        assert_eq!(r.gprm[3], 1029);
        // if (g0 == 1024) goto 7: type 0, imm compare EQ: 00 A1 00 00 04 00 00 07
        assert_eq!(r.exec(&[0x00, 0xA1, 0x00, 0x00, 0x04, 0x00, 0x00, 0x07]), Flow::Goto(7));
        assert_eq!(r.exec(&[0x00, 0xA1, 0x00, 0x00, 0x04, 0x01, 0x00, 0x07]), Flow::Next);
        // SetHL_BTNN #2048 (type 2 direct, sub 6): 56 00 00 00 08 00 00 00
        r.exec(&[0x56, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00]);
        assert_eq!(r.button(), 2);
        // button = g3 (SetHL_BTNN register): 46 00 00 00 00 03 00 00
        r.gprm[3] = 3072;
        r.exec(&[0x46, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00]);
        assert_eq!(r.button(), 3);
    }

    #[test]
    fn jumps_and_links() {
        let mut r = regs();
        // JumpTT 2: 30 02 00 00 00 02 00 00
        assert_eq!(r.exec(&[0x30, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00]), Flow::Link(Link::JumpTt(2), 0));
        // JumpSS VMGM menu 2 (title menu): 30 06 00 00 00 42 00 00
        assert_eq!(r.exec(&[0x30, 0x06, 0x00, 0x00, 0x00, 0x42, 0x00, 0x00]), Flow::Link(Link::VmgmMenu { menu: 2, call: None }, 0));
        // CallSS VMGM pgc 1, resume cell 1: 30 08 00 01 01 C0 00 00
        assert_eq!(r.exec(&[0x30, 0x08, 0x00, 0x01, 0x01, 0xC0, 0x00, 0x00]), Flow::Link(Link::VmgmPgcn { pgcn: 1, call: Some(1) }, 0));
        // LinkPGCN 3: 20 04 00 00 00 00 00 03
        assert_eq!(r.exec(&[0x20, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03]), Flow::Link(Link::Pgcn(3), 0));
        // RSM with button 2: 20 01 00 00 00 00 08 10
        assert_eq!(r.exec(&[0x20, 0x01, 0x00, 0x00, 0x00, 0x00, 0x08, 0x10]), Flow::Link(Link::Resume, 2));
        // Jump only if g1 == g2 (compare registers bytes 6, 7): 30 22 00 00 00 05 01 02
        r.gprm[1] = 4;
        assert_eq!(r.exec(&[0x30, 0x22, 0x00, 0x00, 0x00, 0x05, 0x01, 0x02]), Flow::Next);
        r.gprm[2] = 4;
        assert_eq!(r.exec(&[0x30, 0x22, 0x00, 0x00, 0x00, 0x05, 0x01, 0x02]), Flow::Link(Link::JumpTt(5), 0));
    }

    #[test]
    fn combined_set_compare_link() {
        let mut r = regs();
        // Type 4: g1 = #5, then if g1 == #5 LinkNextPGC: 91 21 00 05 00 05 00 0A
        assert_eq!(r.exec(&[0x91, 0xA1, 0x00, 0x05, 0x00, 0x05, 0x00, 0x0A]), Flow::Link(Link::NextPgc, 0));
        assert_eq!(r.gprm[1], 5);
        // Type 6: if g1 (cr1 byte 3) == #6: g2 = g1; always LinkTopCell: C1 A2 01 01 00 06 00 01
        assert_eq!(r.exec(&[0xC1, 0xA2, 0x01, 0x01, 0x00, 0x06, 0x00, 0x01]), Flow::Link(Link::TopCell, 0));
        assert_eq!(r.gprm[2], 0, "compare false: no set");
        // Type 5 with the compare false: nothing.
        assert_eq!(r.exec(&[0xA1, 0xA2, 0x01, 0x01, 0x00, 0x06, 0x00, 0x01]), Flow::Next);
    }

    #[test]
    fn command_lists_goto_and_break() {
        let mut r = regs();
        let cmds = [
            [0x71, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00], // 1: g0 = 1
            [0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04], // 2: goto 4
            [0x30, 0x02, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00], // 3: JumpTT 9 (skipped)
            [0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 4: break
        ];
        assert_eq!(r.run(&cmds), None);
        assert_eq!(r.gprm[0], 1);
    }
}
