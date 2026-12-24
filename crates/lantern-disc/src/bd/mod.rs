//! Blu-ray (BDMV): index, movie objects and playlists; titles as segments of the clips; HDMV
//! menus (interactive graphics) and their navigation. BD-J (Java) menus are not run.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::fs::DiscFs;
use crate::{DiscError, Segment, Title};

pub mod hdmv;
pub mod ig;
pub mod mpls;
pub mod ts;

pub use mpls::{Index, MovieObject, Object, PlayItem, Playlist};

pub struct Bluray {
    pub fs: Arc<DiscFs>,
    pub index: Index,
    pub objects: Vec<MovieObject>,
    /// Playlists by number.
    pub playlists: BTreeMap<u32, Playlist>,
}

impl Bluray {
    pub fn open(fs: Arc<DiscFs>) -> Result<Bluray, DiscError> {
        let read = |p: &str| fs.read(p).or_else(|_| fs.read(&p.replace("BDMV/", "BDMV/BACKUP/"))).map_err(|e| DiscError::Io(format!("{p}: {e}")));
        let index = Index::parse(&read("BDMV/index.bdmv")?).ok_or_else(|| DiscError::Format("BDMV/index.bdmv is not an index".into()))?;
        let objects = read("BDMV/MovieObject.bdmv").ok().and_then(|b| mpls::movie_objects(&b)).unwrap_or_default();
        let mut playlists = BTreeMap::new();
        for e in fs.list("BDMV/PLAYLIST").map_err(|e| DiscError::Io(format!("BDMV/PLAYLIST: {e}")))?.iter() {
            let Some(stem) = e.name.to_ascii_lowercase().strip_suffix(".mpls").map(str::to_string) else { continue };
            let Ok(n) = stem.parse::<u32>() else { continue };
            if let Some(pl) = read(&format!("BDMV/PLAYLIST/{}", e.name)).ok().and_then(|b| Playlist::parse(&b)) {
                playlists.insert(n, pl);
            }
        }
        Ok(Bluray { fs, index, objects, playlists })
    }

    /// Are the menus HDMV (runnable), rather than BD-J?
    pub fn hdmv(&self) -> bool {
        matches!(self.index.top_menu, Some(Object::Hdmv(_))) || matches!(self.index.first_play, Some(Object::Hdmv(_)))
    }

    /// The playlist a movie object plays first, if any.
    fn object_playlist(&self, obj: usize) -> Option<u32> {
        self.objects.get(obj)?.commands.iter().find_map(|c| {
            let h = hdmv::Insn::decode(c);
            matches!(h.op(), hdmv::Op::PlayPl | hdmv::Op::PlayPlPi | hdmv::Op::PlayPlMk).then_some(c[1]).filter(|_| h.imm1)
        })
    }

    /// Playlist `n` as a title.
    pub fn playlist_title(&self, n: u32, number: usize, name: String) -> Result<Title, DiscError> {
        let pl = self.playlists.get(&n).ok_or_else(|| DiscError::Format(format!("no playlist {n:05}")))?;
        let fps = pl.fps();
        let mut segments = Vec::new();
        let mut starts = Vec::new();
        let mut at = 0usize;
        for (i, it) in pl.items.iter().enumerate() {
            let path = format!("BDMV/STREAM/{}.m2ts", it.clip);
            let source = self.fs.open(&path).map_err(|e| DiscError::Io(format!("{path}: {e}")))?;
            let frames = it.frames(fps).max(1);
            starts.push(at);
            at += frames;
            segments.push(Segment { source, frames, start_pts: Some(it.in_time as i64 * 2), cells: vec![i], file: None, sound: None });
        }
        if segments.is_empty() {
            return Err(DiscError::Format(format!("playlist {n:05} is empty")));
        }
        let mut chapters: Vec<usize> = pl
            .marks
            .iter()
            .filter_map(|&(item, t)| {
                let it = pl.items.get(item as usize)?;
                Some(starts[item as usize] + (t.saturating_sub(it.in_time) as f64 / 45_000.0 * fps).round() as usize)
            })
            .collect();
        chapters.sort_unstable();
        chapters.dedup();
        let audio = pl.items.first().map(|i| i.audio.iter().map(mpls::audio_label).collect()).unwrap_or_default();
        Ok(Title { number, name, segments, fps, chapters, audio, angles: 1 })
    }

    /// The titles: the index's titles that play a playlist, named after it; if there are none
    /// (BD-J discs), every playlist of a minute or more.
    pub fn titles(&self) -> Vec<Title> {
        let mut out = Vec::new();
        for (i, o) in self.index.titles.iter().enumerate() {
            if let Object::Hdmv(obj) = o
                && let Some(pl) = self.object_playlist(*obj as usize)
                && !self.playlists.get(&pl).is_some_and(Playlist::has_ig)
                && let Ok(t) = self.playlist_title(pl, i + 1, format!("Title {} (playlist {pl:05})", i + 1))
            {
                out.push(t);
            }
        }
        if out.is_empty() {
            for (&n, pl) in &self.playlists {
                let secs: f64 = pl.items.iter().map(|i| i.out_time.saturating_sub(i.in_time) as f64 / 45_000.0).sum();
                if secs >= 60.0
                    && let Ok(t) = self.playlist_title(n, n as usize, format!("Playlist {n:05}"))
                {
                    out.push(t);
                }
            }
        }
        out
    }
}
