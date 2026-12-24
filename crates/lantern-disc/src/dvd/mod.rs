//! DVD-Video: the IFO tables, titles as segments of the VOB files, menus and their navigation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lantern_core::ByteSource;

use crate::fs::{Concat, DiscFs, Part};
use crate::{DiscError, Segment, Title};

pub mod ifo;
pub mod nav;
pub mod spu;
pub mod vm;

pub use ifo::{Cell, Ifo, Pgc};

const SECTOR: u64 = 2048;

/// Where a program chain lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Domain {
    /// First play (VMG).
    FirstPlay,
    /// VMG menus.
    Vmgm,
    /// Menus of title set n (1-based).
    Vtsm(u8),
    /// Titles of title set n (1-based).
    Title(u8),
}

pub struct Dvd {
    pub fs: Arc<DiscFs>,
    pub vmg: Ifo,
    /// Title sets, index = VTS number - 1.
    pub vts: Vec<Ifo>,
    vobs: Mutex<HashMap<Domain, Arc<dyn ByteSource>>>,
}

impl Dvd {
    pub fn open(fs: Arc<DiscFs>) -> Result<Dvd, DiscError> {
        let read = |name: &str| -> Result<Ifo, DiscError> {
            let path = format!("VIDEO_TS/{name}");
            let b = fs.read(&path).or_else(|_| fs.read(&path.replace(".IFO", ".BUP"))).map_err(|e| DiscError::Io(format!("{path}: {e}")))?;
            Ifo::parse(&b).map_err(|e| DiscError::Format(format!("{path}: {e}")))
        };
        let vmg = read("VIDEO_TS.IFO")?;
        let mut vts = Vec::new();
        for n in 1..=vmg.title_sets.min(99) {
            // A missing or broken title set is kept empty, so numbering stays right.
            vts.push(read(&format!("VTS_{n:02}_0.IFO")).unwrap_or_default());
        }
        Ok(Dvd { fs, vmg, vts, vobs: Mutex::new(HashMap::new()) })
    }

    /// The IFO of a domain.
    pub fn ifo(&self, d: Domain) -> Option<&Ifo> {
        match d {
            Domain::FirstPlay | Domain::Vmgm => Some(&self.vmg),
            Domain::Vtsm(n) | Domain::Title(n) => self.vts.get((n as usize).checked_sub(1)?),
        }
    }

    /// The program chain `pgcn` (1-based) of a domain.
    pub fn pgc(&self, d: Domain, pgcn: usize) -> Option<&Pgc> {
        match d {
            Domain::FirstPlay => self.vmg.first_play.as_ref(),
            Domain::Vmgm | Domain::Vtsm(_) => self.ifo(d)?.menu_pgcs().get(pgcn.checked_sub(1)?).map(|e| &e.pgc),
            Domain::Title(_) => self.ifo(d)?.pgcs.get(pgcn.checked_sub(1)?).map(|e| &e.pgc),
        }
    }

    /// The VOB set of a domain: `VIDEO_TS.VOB`, `VTS_nn_0.VOB`, or `VTS_nn_1..9.VOB` joined.
    pub fn vobs(&self, d: Domain) -> Result<Arc<dyn ByteSource>, DiscError> {
        let key = if d == Domain::FirstPlay { Domain::Vmgm } else { d };
        if let Some(v) = self.vobs.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(v.clone());
        }
        let names: Vec<String> = match key {
            Domain::FirstPlay | Domain::Vmgm => vec!["VIDEO_TS.VOB".into()],
            Domain::Vtsm(n) => vec![format!("VTS_{n:02}_0.VOB")],
            Domain::Title(n) => (1..=9).map(|i| format!("VTS_{n:02}_{i}.VOB")).collect(),
        };
        let mut parts = Vec::new();
        for name in names {
            let path = format!("VIDEO_TS/{name}");
            if !self.fs.exists(&path) {
                if parts.is_empty() && !matches!(key, Domain::Title(_)) {
                    return Err(DiscError::Io(format!("{path} is missing")));
                }
                break;
            }
            let f = self.fs.open(&path).map_err(|e| DiscError::Io(format!("{path}: {e}")))?;
            parts.push(Part { len: f.len(), source: f, start: 0 });
        }
        if parts.is_empty() {
            return Err(DiscError::Io(format!("no VOB files for {key:?}")));
        }
        let v: Arc<dyn ByteSource> = Arc::new(Concat::new(parts, format!("{}:{key:?}", self.fs.origin.display())));
        self.vobs.lock().unwrap_or_else(|e| e.into_inner()).insert(key, v.clone());
        Ok(v)
    }

    /// The cells `cells` (indexes into `pgc.cells`) as segments: neighbouring cells of the same VOB
    /// that follow each other on the disc are one segment (their timestamps run on). Angle blocks
    /// play their first angle.
    pub fn segments(&self, d: Domain, pgc: &Pgc, cells: &[usize]) -> Result<Vec<Segment>, DiscError> {
        let vobs = self.vobs(d)?;
        let mut out: Vec<(u32, u32, u16, usize, Vec<usize>)> = Vec::new(); // first, last sector, vob, frames, cells
        for &i in cells {
            let Some(c) = pgc.cells.get(i) else { continue };
            if c.block_type == 1 && c.block_mode >= 2 {
                continue;
            }
            match out.last_mut() {
                Some(s) if s.2 == c.vob_id && s.1.checked_add(1) == Some(c.first_sector) => {
                    s.1 = c.last_sector;
                    s.3 += c.frames;
                    s.4.push(i);
                }
                _ => out.push((c.first_sector, c.last_sector, c.vob_id, c.frames, vec![i])),
            }
        }
        Ok(out
            .into_iter()
            .map(|(a, b, _, frames, cells)| {
                let start = a as u64 * SECTOR;
                let len = (b.saturating_sub(a) as u64 + 1) * SECTOR;
                let len = len.min(vobs.len().saturating_sub(start));
                let source: Arc<dyn ByteSource> =
                    Arc::new(Concat::new(vec![Part { source: vobs.clone(), start, len }], format!("{} sectors {a}-{b}", vobs.name())));
                let start_pts = nav::vobu_start_ptm(source.as_ref()).map(|p| p as i64);
                Segment { source, frames, start_pts, cells, file: None, sound: None }
            })
            .collect())
    }

    /// Are the title VOBs CSS-scrambled? Looks at the PES headers of the first packs of the
    /// first title set.
    pub fn scrambled(&self) -> bool {
        let Ok(v) = self.vobs(Domain::Title(1)) else { return false };
        let mut b = vec![0u8; 64 * SECTOR as usize];
        let n = v.read_at(0, &mut b).unwrap_or(0);
        b[..n].as_chunks::<{ SECTOR as usize }>().0.iter().any(|p| {
            if p[..4] != [0, 0, 1, 0xBA] {
                return false;
            }
            let o = 14 + (p[13] & 7) as usize;
            // Video or private stream 1: PES flags byte, scrambling control in bits 5-4.
            p.len() > o + 6 && p[o..o + 3] == [0, 0, 1] && matches!(p[o + 3], 0xE0 | 0xBD) && (p[o + 6] >> 4) & 3 != 0
        })
    }

    fn fps(rate: u32) -> f64 {
        if rate == 30 { 30_000.0 / 1001.0 } else { 25.0 }
    }

    /// Title `ttn` (1-based, the disc's title number): its program chains from the first chapter
    /// on, following "next PGC" links within the title.
    pub fn title(&self, ttn: usize) -> Result<Title, DiscError> {
        let t = self.vmg.titles.get(ttn.wrapping_sub(1)).ok_or_else(|| DiscError::Format(format!("no title {ttn}")))?;
        let d = Domain::Title(t.vts);
        let vts = self.ifo(d).ok_or_else(|| DiscError::Format(format!("title {ttn}: title set {} is missing", t.vts)))?;
        let ptts = vts.ptt.get((t.vts_ttn as usize).wrapping_sub(1)).cloned().unwrap_or_default();
        let (first_pgcn, first_pgn) = ptts.first().copied().unwrap_or((1, 1));
        let mut segments = Vec::new();
        let mut chapters = Vec::new();
        let mut frames = 0usize;
        let mut rate = 25;
        let mut pgcn = first_pgcn as usize;
        let mut visited = Vec::new();
        let mut pgns = first_pgn as usize;
        while let Some(pgc) = self.pgc(d, pgcn).filter(|_| !visited.contains(&pgcn)) {
            visited.push(pgcn);
            if let Some(c) = pgc.cells.first() {
                rate = c.rate;
            }
            let entry = pgc.programs.get(pgns.saturating_sub(1)).map_or(1, |&c| c as usize).max(1);
            let cells: Vec<usize> = (entry - 1..pgc.cells.len()).collect();
            // Chapter starts within this PGC.
            for &(pn, pg) in &ptts {
                if pn as usize == pgcn {
                    let cell = pgc.programs.get((pg as usize).saturating_sub(1)).map_or(1, |&c| c as usize);
                    let before: usize = pgc.cells.iter().take(cell.saturating_sub(1)).skip(entry - 1).filter(|c| !(c.block_type == 1 && c.block_mode >= 2)).map(|c| c.frames).sum();
                    chapters.push(frames + before);
                }
            }
            let segs = self.segments(d, pgc, &cells)?;
            frames += segs.iter().map(|s| s.frames).sum::<usize>();
            segments.extend(segs);
            let next = pgc.next as usize;
            match vts.pgcs.get(next.wrapping_sub(1)) {
                Some(e) if e.id == t.vts_ttn => {
                    pgcn = next;
                    pgns = 1;
                }
                _ => break,
            }
        }
        chapters.sort_unstable();
        chapters.dedup();
        if segments.is_empty() {
            return Err(DiscError::Format(format!("title {ttn} has no cells")));
        }
        let audio = vts.audio.iter().map(|a| a.label()).collect();
        Ok(Title { number: ttn, name: format!("Title {ttn}"), segments, fps: Self::fps(rate), chapters, audio, angles: t.angles.max(1) })
    }

    /// All titles; broken ones are left out.
    pub fn titles(&self) -> Vec<Title> {
        (1..=self.vmg.titles.len()).filter_map(|t| self.title(t).ok()).collect()
    }

    /// Program chain `pgcn` of domain `d` as a playable title, from cell `from` (0-based) on.
    pub fn pgc_title(&self, d: Domain, pgcn: usize, from: usize, name: String) -> Result<Title, DiscError> {
        let pgc = self.pgc(d, pgcn).ok_or_else(|| DiscError::Format(format!("no PGC {pgcn} in {d:?}")))?;
        let cells: Vec<usize> = (from..pgc.cells.len()).collect();
        let segments = self.segments(d, pgc, &cells)?;
        let rate = pgc.cells.first().map_or(25, |c| c.rate);
        let ifo = self.ifo(d);
        let audio = match d {
            Domain::Title(_) => ifo.map(|i| i.audio.iter().map(|a| a.label()).collect()),
            _ => ifo.map(|i| i.menu_audio.iter().map(|a| a.label()).collect()),
        };
        Ok(Title { number: 0, name, segments, fps: Self::fps(rate), chapters: Vec::new(), audio: audio.unwrap_or_default(), angles: 1 })
    }
}
