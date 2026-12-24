//! The HDMV navigation machine: movie objects (12-byte commands with GPR/PSR registers) that play
//! playlists, jump between titles and objects, and the interactive-graphics menus whose buttons
//! run commands of their own.

use std::sync::Arc;

use super::ig::{self, Menu, State};
use super::mpls::HdmvCommand;
use super::{Bluray, Object};
use crate::{DiscError, Dir, Outcome, Overlay, Playing, Title};

/// HDMV operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Nop,
    Goto,
    Break,
    JumpObject,
    JumpTitle,
    CallObject,
    CallTitle,
    Resume,
    PlayPl,
    PlayPlPi,
    PlayPlMk,
    TerminatePl,
    LinkPi,
    LinkMk,
    /// Compare (operator 1-7: BC EQ NE GE GT LE LT); false skips the next command.
    Cmp(u8),
    /// Set (operator 1-15: move swap add sub mul div mod rnd and or xor bitset bitclr shl shr).
    Set(u8),
    SetStream,
    SetNvTimer,
    SetButtonPage,
    EnableButton,
    DisableButton,
    SetSecondaryStream,
    PopupOff,
    StillOn,
    StillOff,
    Unknown,
}

/// A decoded instruction word.
#[derive(Clone, Copy, Debug)]
pub struct Insn {
    pub grp: u8,
    pub sub: u8,
    pub imm1: bool,
    pub imm2: bool,
    pub branch: u8,
    pub cmp: u8,
    pub set: u8,
}

impl Insn {
    pub fn decode(c: &HdmvCommand) -> Insn {
        let w = c[0];
        Insn {
            grp: (w >> 27 & 3) as u8,
            sub: (w >> 24 & 7) as u8,
            imm1: w >> 23 & 1 != 0,
            imm2: w >> 22 & 1 != 0,
            branch: (w >> 16 & 0xF) as u8,
            cmp: (w >> 8 & 0xF) as u8,
            set: (w & 0x1F) as u8,
        }
    }

    pub fn op(&self) -> Op {
        match (self.grp, self.sub) {
            (0, 0) => match self.branch {
                0 => Op::Nop,
                1 => Op::Goto,
                2 => Op::Break,
                _ => Op::Unknown,
            },
            (0, 1) => match self.branch {
                0 => Op::JumpObject,
                1 => Op::JumpTitle,
                2 => Op::CallObject,
                3 => Op::CallTitle,
                4 => Op::Resume,
                _ => Op::Unknown,
            },
            (0, 2) => match self.branch {
                0 => Op::PlayPl,
                1 => Op::PlayPlPi,
                2 => Op::PlayPlMk,
                3 => Op::TerminatePl,
                4 => Op::LinkPi,
                5 => Op::LinkMk,
                _ => Op::Unknown,
            },
            (1, _) => Op::Cmp(self.cmp),
            (2, 0) => Op::Set(self.set),
            (2, 1) => match self.set {
                1 => Op::SetStream,
                2 => Op::SetNvTimer,
                3 => Op::SetButtonPage,
                4 => Op::EnableButton,
                5 => Op::DisableButton,
                6 => Op::SetSecondaryStream,
                7 => Op::PopupOff,
                8 => Op::StillOn,
                9 => Op::StillOff,
                _ => Op::Unknown,
            },
            _ => Op::Unknown,
        }
    }
}

/// Player status registers and general purpose registers.
#[derive(Clone)]
pub struct Regs {
    pub gpr: Vec<u32>,
    pub psr: [u32; 128],
    rng: u32,
}

impl Default for Regs {
    fn default() -> Regs {
        let mut psr = [0u32; 128];
        psr[0] = 1; // IG stream
        psr[1] = 1; // primary audio stream
        psr[2] = 0x0FFF; // PG stream: none
        psr[3] = 1; // angle
        psr[4] = 0xFFFF; // title
        psr[5] = 0xFFFF; // chapter
        psr[10] = 0xFFFF; // selected button: none
        psr[11] = 0; // page
        psr[13] = 0xFF; // parental level
        psr[15] = 0xFFFF; // audio capability
        psr[16] = u32::from_be_bytes([0, b'e', b'n', b'g']);
        psr[17] = psr[16];
        psr[18] = psr[16];
        psr[19] = u32::from_be_bytes([0, 0, b'a', b't']);
        psr[20] = 0x07; // region A/B/C
        psr[29] = 0x03; // video capability
        psr[31] = 0x0300; // profile 2
        Regs { gpr: vec![0; 4096], psr, rng: 0x9E37_79B9 }
    }
}

impl Regs {
    fn read(&self, r: u32) -> u32 {
        if r & 0x8000_0000 != 0 { self.psr[(r & 0x7F) as usize] } else { self.gpr[(r & 0xFFF) as usize] }
    }

    fn write(&mut self, r: u32, v: u32) {
        // Only GPRs are writable by commands.
        if r & 0x8000_0000 == 0 {
            self.gpr[(r & 0xFFF) as usize] = v;
        }
    }

    fn operand(&self, imm: bool, v: u32) -> u32 {
        if imm { v } else { self.read(v) }
    }

    fn random(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng
    }
}

/// What a command list asks for when it stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Branch {
    End,
    JumpObject(u32),
    JumpTitle(u32),
    CallObject(u32),
    CallTitle(u32),
    Resume,
    Play { playlist: u32, item: Option<u32>, mark: Option<u32> },
    TerminatePl,
    LinkPi(u32),
    LinkMk(u32),
}

/// Where a movie object is, to go on after a playlist or resume after a call.
#[derive(Clone, Copy, Debug)]
struct ObjectPos {
    object: usize,
    /// Next command.
    pc: usize,
}

#[derive(Clone)]
struct PlayState {
    playlist: u32,
    title: Arc<Title>,
    /// First frame of each play item.
    starts: Vec<usize>,
    item: usize,
    menu: Option<Arc<Menu>>,
}

#[derive(Clone)]
struct Suspended {
    pos: ObjectPos,
    play: Option<(PlayState, usize)>,
    psr: [u32; 128],
}

/// A Blu-ray being navigated like a player does.
pub struct BdNav {
    pub bd: Arc<Bluray>,
    pub regs: Regs,
    /// The movie object running (and where to go on when its playlist ends).
    pos: Option<ObjectPos>,
    play: Option<PlayState>,
    suspended: Option<Suspended>,
    /// Frame where playback stops next.
    until: usize,
    /// IG: buttons disabled by commands.
    disabled: Vec<u16>,
    /// The shown button of each button overlap group, when commands chose one.
    activated: Option<u16>,
    /// The pop-up menu is open.
    popup: bool,
}

/// IG stream read at most (bytes of the clip) for a menu.
const IG_READ: u64 = 16 << 20;

impl BdNav {
    pub fn new(bd: Arc<Bluray>) -> BdNav {
        BdNav { bd, regs: Regs::default(), pos: None, play: None, suspended: None, until: 0, disabled: Vec::new(), activated: None, popup: false }
    }

    pub fn start(&mut self) -> Result<Outcome, DiscError> {
        match self.bd.index.first_play.clone() {
            Some(Object::Hdmv(o)) => self.run_object(o as usize, 0),
            _ => self.top_menu(),
        }
    }

    pub fn top_menu(&mut self) -> Result<Outcome, DiscError> {
        match self.bd.index.top_menu.clone() {
            Some(Object::Hdmv(o)) => {
                self.regs.psr[4] = 0;
                self.save_resume();
                self.run_object(o as usize, 0)
            }
            Some(Object::Bdj(_)) => Err(DiscError::Format("this disc's menu is BD-J (Java), which Lantern cannot run".into())),
            _ => Ok(Outcome::Nothing),
        }
    }

    pub fn play_title(&mut self, n: usize) -> Result<Outcome, DiscError> {
        self.branch(Branch::JumpTitle(n as u32))
    }

    pub fn playing(&self) -> Option<Playing> {
        let p = self.play.as_ref()?;
        Some(Playing { key: format!("bd:{}", p.playlist), title: p.title.clone(), menu: p.menu.is_some() })
    }

    pub fn location(&self) -> String {
        match &self.play {
            None => "stopped".into(),
            Some(p) if p.menu.is_some() => format!("menu (playlist {:05})", p.playlist),
            Some(p) => format!("title {} (playlist {:05}, item {})", self.regs.psr[4], p.playlist, p.item + 1),
        }
    }

    fn menu(&self) -> Option<&Menu> {
        let m = self.play.as_ref()?.menu.as_deref()?;
        (!m.popup || self.popup).then_some(m)
    }

    fn page(&self) -> Option<&ig::Page> {
        self.menu()?.page(self.regs.psr[11] as u8)
    }

    pub fn has_buttons(&self) -> bool {
        self.page().is_some_and(|p| p.bogs.iter().any(|b| !b.buttons.is_empty()))
    }

    /// The button shown in a group: the selected one if it is in the group, else the group's
    /// default (if enabled), else its first enabled button.
    fn shown(&self, bog: &ig::Bog) -> Option<u16> {
        let sel = self.regs.psr[10] as u16;
        let enabled = |id: u16| !self.disabled.contains(&id);
        if bog.buttons.iter().any(|k| k.id == sel) && enabled(sel) {
            return Some(sel);
        }
        if bog.default_button != 0xFFFF && enabled(bog.default_button) && bog.buttons.iter().any(|k| k.id == bog.default_button) {
            return Some(bog.default_button);
        }
        bog.buttons.iter().map(|k| k.id).find(|&id| enabled(id))
    }

    /// The selectable buttons now on screen.
    fn visible(&self) -> Vec<u16> {
        self.page().map_or(Vec::new(), |p| p.bogs.iter().filter_map(|b| self.shown(b)).collect())
    }

    fn selected(&self) -> Option<u16> {
        let v = self.visible();
        let s = self.regs.psr[10] as u16;
        if v.contains(&s) { Some(s) } else { None }
    }

    /// Make sure a valid button is selected (the page's default, else the first).
    fn fix_selection(&mut self) {
        if self.selected().is_some() {
            return;
        }
        let v = self.visible();
        let def = self.page().map(|p| p.default_selected).filter(|d| v.contains(d));
        if let Some(b) = def.or(v.first().copied()) {
            self.regs.psr[10] = b as u32;
        }
    }

    pub fn overlay(&self) -> Option<Overlay> {
        let menu = self.menu()?;
        let page = self.page()?;
        let sel = self.selected();
        let act = self.activated;
        menu.render(page, &|b| self.shown(b), &|id| {
            if act == Some(id) {
                State::Activated
            } else if sel == Some(id) {
                State::Selected
            } else {
                State::Normal
            }
        })
    }

    pub fn button_at(&self, x: f32, y: f32) -> Option<u16> {
        let menu = self.menu()?;
        let page = self.page()?;
        self.visible().into_iter().find(|&id| {
            menu.button(page, id).is_some_and(|(k, w, h)| x >= k.x as f32 && x < (k.x + w) as f32 && y >= k.y as f32 && y < (k.y + h) as f32)
        })
    }

    /// The visible buttons and their rectangles (x0, y0, x1, y1).
    pub fn button_rects(&self) -> Vec<(u16, [f32; 4])> {
        let (Some(menu), Some(page)) = (self.menu(), self.page()) else { return Vec::new() };
        self.visible()
            .into_iter()
            .filter_map(|id| {
                let (k, w, h) = menu.button(page, id)?;
                Some((id, [k.x as f32, k.y as f32, (k.x + w) as f32, (k.y + h) as f32]))
            })
            .collect()
    }

    pub fn selected_button(&self) -> Option<u16> {
        self.selected()
    }

    pub fn select(&mut self, dir: Dir) -> Result<Outcome, DiscError> {
        let Some(cur) = self.selected() else { return Ok(Outcome::Nothing) };
        let (Some(menu), Some(page)) = (self.menu(), self.page()) else { return Ok(Outcome::Nothing) };
        let Some((k, _, _)) = menu.button(page, cur) else { return Ok(Outcome::Nothing) };
        let to = match dir {
            Dir::Up => k.up,
            Dir::Down => k.down,
            Dir::Left => k.left,
            Dir::Right => k.right,
        };
        self.select_button(to)
    }

    pub fn select_button(&mut self, id: u16) -> Result<Outcome, DiscError> {
        if !self.visible().contains(&id) || self.selected() == Some(id) {
            return Ok(Outcome::Nothing);
        }
        self.regs.psr[10] = id as u32;
        self.activated = None;
        let auto = self.menu().zip(self.page()).and_then(|(m, p)| m.button(p, id)).is_some_and(|b| b.0.auto_action);
        if auto {
            return self.activate();
        }
        Ok(Outcome::Highlight)
    }

    pub fn activate(&mut self) -> Result<Outcome, DiscError> {
        let Some(id) = self.selected() else { return Ok(Outcome::Nothing) };
        let cmds = match self.menu().zip(self.page()).and_then(|(m, p)| m.button(p, id)) {
            Some((k, _, _)) => k.commands.clone(),
            None => return Ok(Outcome::Nothing),
        };
        self.activated = Some(id);
        let b = self.exec(&cmds, &mut 0);
        if b == Branch::End {
            // Commands that only set registers or pages: show the result.
            self.activated = None;
            self.fix_selection();
            return Ok(Outcome::Highlight);
        }
        self.branch(b)
    }

    pub fn reached(&mut self) -> Result<Outcome, DiscError> {
        let Some(p) = &self.play else { return Ok(Outcome::Stopped) };
        let item = p.starts.partition_point(|&s| s <= self.until).saturating_sub(1);
        let it = self.bd.playlists.get(&p.playlist).and_then(|pl| pl.items.get(item)).cloned().unwrap_or_default();
        if let Some(pl) = self.play.as_mut() {
            pl.item = item;
        }
        match it.still_mode {
            2 => Ok(Outcome::Still(None)),
            1 if it.still_time > 0 => Ok(Outcome::Still(Some(it.still_time))),
            _ => self.still_over(),
        }
    }

    pub fn still_over(&mut self) -> Result<Outcome, DiscError> {
        let Some(p) = self.play.clone() else { return Ok(Outcome::Stopped) };
        if p.item + 1 < p.starts.len() {
            return self.play_item(p.item + 1);
        }
        // The playlist is over: the movie object goes on.
        self.play = None;
        match self.pos {
            Some(pos) => self.run_object(pos.object, pos.pc),
            None => Ok(Outcome::Stopped),
        }
    }

    pub fn seeked(&mut self, frame: usize) -> Result<Outcome, DiscError> {
        let Some(p) = &self.play else { return Ok(Outcome::Nothing) };
        let item = p.starts.partition_point(|&s| s <= frame).saturating_sub(1);
        if item != p.item {
            self.enter_item(item)?;
        }
        self.until = self.item_stop();
        Ok(Outcome::Play { from: frame, until: self.until })
    }

    /// Run `cmds` from `*pc` until a branch.
    fn exec(&mut self, cmds: &[HdmvCommand], pc: &mut usize) -> Branch {
        let mut steps = 0;
        while *pc < cmds.len() && steps < 100_000 {
            steps += 1;
            let c = cmds[*pc];
            *pc += 1;
            let i = Insn::decode(&c);
            let a = self.regs.operand(i.imm1, c[1]);
            let b = self.regs.operand(i.imm2, c[2]);
            match i.op() {
                Op::Nop => {}
                Op::Goto => *pc = a as usize,
                Op::Break => return Branch::End,
                Op::JumpObject => return Branch::JumpObject(a),
                Op::JumpTitle => return Branch::JumpTitle(a),
                Op::CallObject => return Branch::CallObject(a),
                Op::CallTitle => return Branch::CallTitle(a),
                Op::Resume => return Branch::Resume,
                Op::PlayPl => return Branch::Play { playlist: a, item: None, mark: None },
                Op::PlayPlPi => return Branch::Play { playlist: a, item: Some(b), mark: None },
                Op::PlayPlMk => return Branch::Play { playlist: a, item: None, mark: Some(b) },
                Op::TerminatePl => return Branch::TerminatePl,
                Op::LinkPi => return Branch::LinkPi(a),
                Op::LinkMk => return Branch::LinkMk(a),
                Op::Cmp(op) => {
                    let ok = match op {
                        1 => a & b != 0,
                        2 => a == b,
                        3 => a != b,
                        4 => a >= b,
                        5 => a > b,
                        6 => a <= b,
                        7 => a < b,
                        _ => true,
                    };
                    if !ok {
                        *pc += 1;
                    }
                }
                Op::Set(op) => {
                    let v = match op {
                        1 => b,
                        2 => {
                            if !i.imm2 {
                                self.regs.write(c[2], a);
                            }
                            b
                        }
                        3 => a.wrapping_add(b),
                        4 => a.saturating_sub(b),
                        5 => a.wrapping_mul(b),
                        6 => a.checked_div(b).unwrap_or(0xFFFF_FFFF),
                        7 => a.checked_rem(b).unwrap_or(0xFFFF_FFFF),
                        8 => {
                            if b == 0 {
                                0
                            } else {
                                1 + self.regs.random() % b
                            }
                        }
                        9 => a & b,
                        10 => a | b,
                        11 => a ^ b,
                        12 => a | 1u32.checked_shl(b).unwrap_or(0),
                        13 => a & !1u32.checked_shl(b).unwrap_or(0),
                        14 => a.checked_shl(b).unwrap_or(0),
                        15 => a.checked_shr(b).unwrap_or(0),
                        _ => a,
                    };
                    self.regs.write(c[1], v);
                }
                Op::SetButtonPage => {
                    // dst: button (flag bit 31, id in the low 16 bits); src: page (flag bit 31,
                    // id in the low 8 bits). Register operands keep their flags.
                    let dst = if i.imm1 { c[1] } else { (c[1] & 0xC000_0000) | (self.regs.read(c[1] & 0xFFF) & 0x3FFF_FFFF) };
                    let src = if i.imm2 { c[2] } else { (c[2] & 0xC000_0000) | (self.regs.read(c[2] & 0xFFF) & 0x3FFF_FFFF) };
                    if src & 0x8000_0000 != 0 {
                        self.regs.psr[11] = src & 0xFF;
                    }
                    if dst & 0x8000_0000 != 0 {
                        self.regs.psr[10] = dst & 0xFFFF;
                    }
                }
                Op::EnableButton => self.disabled.retain(|&d| d != a as u16),
                Op::DisableButton => self.disabled.push(a as u16),
                Op::PopupOff => self.popup = false,
                Op::SetStream => {
                    // Primary audio (flag bit 31 of the source, number in bits 16-23).
                    let v = if i.imm2 { c[2] } else { self.regs.read(c[2] & 0xFFF) };
                    if v & 0x8000_0000 != 0 {
                        self.regs.psr[1] = (v >> 16) & 0xFF;
                    }
                }
                Op::SetNvTimer | Op::SetSecondaryStream | Op::StillOn | Op::StillOff | Op::Unknown => {}
            }
        }
        Branch::End
    }

    /// Run movie object `obj` from command `pc`.
    fn run_object(&mut self, obj: usize, pc: usize) -> Result<Outcome, DiscError> {
        let cmds = self.bd.objects.get(obj).ok_or_else(|| DiscError::Format(format!("no movie object {obj}")))?.commands.clone();
        let mut pc = pc;
        let b = self.exec(&cmds, &mut pc);
        self.pos = Some(ObjectPos { object: obj, pc });
        self.branch(b)
    }

    fn save_resume(&mut self) {
        if let (Some(pos), Some(p)) = (self.pos, &self.play)
            && p.menu.is_none()
        {
            self.suspended = Some(Suspended { pos, play: Some((p.clone(), self.until)), psr: self.regs.psr });
        }
    }

    fn title_object(&self, n: u32) -> Option<usize> {
        match self.bd.index.titles.get((n as usize).checked_sub(1)?)? {
            Object::Hdmv(o) => Some(*o as usize),
            _ => None,
        }
    }

    fn branch(&mut self, mut b: Branch) -> Result<Outcome, DiscError> {
        for _ in 0..256 {
            match b {
                Branch::End => {
                    self.play = None;
                    return Ok(Outcome::Stopped);
                }
                Branch::JumpObject(o) => return self.run_object(o as usize, 0),
                Branch::CallObject(o) => {
                    self.save_resume();
                    return self.run_object(o as usize, 0);
                }
                Branch::JumpTitle(t) | Branch::CallTitle(t) => {
                    if matches!(b, Branch::CallTitle(_)) {
                        self.save_resume();
                    }
                    let o = self.title_object(t).ok_or_else(|| DiscError::Format(format!("title {t} is not an HDMV title")))?;
                    self.regs.psr[4] = t;
                    return self.run_object(o, 0);
                }
                Branch::Resume => {
                    let Some(s) = self.suspended.take() else {
                        b = Branch::End;
                        continue;
                    };
                    self.regs.psr = s.psr;
                    self.pos = Some(s.pos);
                    match s.play {
                        Some((p, until)) => {
                            let frame = p.starts[p.item];
                            let _ = until;
                            self.play = Some(p);
                            return self.seeked(frame);
                        }
                        None => return self.run_object(s.pos.object, s.pos.pc),
                    }
                }
                Branch::Play { playlist, item, mark } => return self.play_playlist(playlist, item, mark),
                Branch::TerminatePl => {
                    self.play = None;
                    match self.pos {
                        Some(pos) => return self.run_object(pos.object, pos.pc),
                        None => b = Branch::End,
                    }
                }
                Branch::LinkPi(i) => return self.play_item(i as usize),
                Branch::LinkMk(m) => {
                    let Some(p) = &self.play else { return Ok(Outcome::Nothing) };
                    let pl = p.playlist;
                    return self.play_playlist(pl, None, Some(m));
                }
            }
        }
        Err(DiscError::Format("the disc's commands loop without playing anything".into()))
    }

    fn play_playlist(&mut self, n: u32, item: Option<u32>, mark: Option<u32>) -> Result<Outcome, DiscError> {
        let pl = self.bd.playlists.get(&n).ok_or_else(|| DiscError::Format(format!("no playlist {n:05}")))?;
        let same = self.play.as_ref().is_some_and(|p| p.playlist == n);
        if !same {
            let title = Arc::new(self.bd.playlist_title(n, self.regs.psr[4] as usize, format!("Playlist {n:05}"))?);
            let mut starts = Vec::new();
            let mut at = 0;
            for s in &title.segments {
                starts.push(at);
                at += s.frames;
            }
            self.play = Some(PlayState { playlist: n, title, starts, item: 0, menu: None });
        }
        self.regs.psr[6] = n;
        let (item, frame) = match (item, mark) {
            (Some(i), _) => (i as usize, None),
            (_, Some(m)) => {
                let fps = pl.fps();
                let marks: Vec<(u16, u32)> = pl.marks.clone();
                match marks.get(m as usize) {
                    Some(&(i, t)) => {
                        let it = &pl.items[i as usize];
                        let off = (t.saturating_sub(it.in_time) as f64 / 45_000.0 * fps).round() as usize;
                        (i as usize, Some(off))
                    }
                    None => (0, None),
                }
            }
            _ => (0, None),
        };
        let o = self.play_item(item)?;
        match (o, frame) {
            (Outcome::Play { from, .. }, Some(off)) => self.seeked(from + off),
            _ => Ok(o),
        }
    }

    /// Enter play item `i` of the current playlist: its menu, if it has one.
    fn enter_item(&mut self, i: usize) -> Result<(), DiscError> {
        let Some(p) = self.play.as_mut() else { return Ok(()) };
        let i = i.min(p.starts.len().saturating_sub(1));
        p.item = i;
        self.regs.psr[7] = i as u32;
        let it = self.bd.playlists.get(&p.playlist).and_then(|pl| pl.items.get(i)).cloned().unwrap_or_default();
        let menu = match it.ig.first() {
            Some(ig) => {
                let src = p.title.segments[i].source.clone();
                let pes = super::ts::pes_payloads(src.as_ref(), ig.pid, IG_READ, &|s| ig::complete(s));
                ig::parse(&pes).map(Arc::new)
            }
            None => None,
        };
        let has = menu.is_some();
        if let Some(p) = self.play.as_mut() {
            p.menu = menu;
        }
        if has {
            self.disabled.clear();
            self.activated = None;
            self.popup = false;
            self.regs.psr[11] = self.play.as_ref().and_then(|p| p.menu.as_ref()).and_then(|m| m.pages.first()).map_or(0, |p| p.id as u32);
            self.fix_selection();
        }
        Ok(())
    }

    /// The last frame of the current item if it ends in a still or the playlist ends there, else
    /// of the last item.
    fn item_stop(&self) -> usize {
        let Some(p) = &self.play else { return 0 };
        let items = self.bd.playlists.get(&p.playlist).map(|pl| pl.items.clone()).unwrap_or_default();
        let total = p.title.frames();
        for i in p.item..p.starts.len() {
            let end = p.starts.get(i + 1).copied().unwrap_or(total).saturating_sub(1);
            if items.get(i).is_some_and(|it| it.still_mode != 0) || i + 1 == p.starts.len() {
                return end;
            }
        }
        total.saturating_sub(1)
    }

    fn play_item(&mut self, i: usize) -> Result<Outcome, DiscError> {
        self.enter_item(i)?;
        let Some(p) = &self.play else { return Ok(Outcome::Stopped) };
        let from = p.starts.get(p.item).copied().unwrap_or(0);
        self.until = self.item_stop();
        Ok(Outcome::Play { from, until: self.until })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_instructions() {
        // From a real MovieObject.bdmv: PlayPL 1; GPR2 = 0; JumpTitle 4; SetButtonPage.
        let play = Insn::decode(&[0x2280_0000, 1, 0]);
        assert_eq!((play.op(), play.imm1), (Op::PlayPl, true));
        let mov = Insn::decode(&[0x5040_0001, 2, 0]);
        assert_eq!((mov.op(), mov.imm1, mov.imm2), (Op::Set(1), false, true));
        assert_eq!(Insn::decode(&[0x2181_0000, 4, 0]).op(), Op::JumpTitle);
        assert_eq!(Insn::decode(&[0x5140_0003, 0x8000_0002, 0]).op(), Op::SetButtonPage);
        assert_eq!(Insn::decode(&[0x4840_0300, 2, 0]).op(), Op::Cmp(3));
    }
}
