//! Blu-ray tables: `index.bdmv` (first playback, top menu, titles), `MovieObject.bdmv` (HDMV
//! command programs) and `PLAYLIST/*.mpls` (play items, streams, chapter marks).

use crate::util::{be16, be32, slice, u8_at};

/// What an index entry runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    /// HDMV movie object number.
    Hdmv(u16),
    /// BD-J object (Java; cannot be run).
    Bdj(String),
    None,
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    pub first_play: Option<Object>,
    pub top_menu: Option<Object>,
    pub titles: Vec<Object>,
}

fn playback_object(b: &[u8], o: usize) -> Object {
    match u8_at(b, o) >> 6 {
        1 => Object::Hdmv(be16(b, o + 6)),
        2 => Object::Bdj(String::from_utf8_lossy(slice(b, o + 6, 5)).into_owned()),
        _ => Object::None,
    }
}

impl Index {
    pub fn parse(b: &[u8]) -> Option<Index> {
        if slice(b, 0, 4) != b"INDX" {
            return None;
        }
        let o = be32(b, 8) as usize + 4;
        let first_play = Some(playback_object(b, o));
        let top_menu = Some(playback_object(b, o + 12));
        let n = be16(b, o + 24) as usize;
        let titles = (0..n.min(1000)).map(|i| playback_object(b, o + 26 + 12 * i)).collect();
        Some(Index { first_play, top_menu, titles })
    }
}

/// An HDMV command: instruction word, destination and source operands.
pub type HdmvCommand = [u32; 3];

#[derive(Clone, Debug, Default)]
pub struct MovieObject {
    pub resume: bool,
    pub menu_call_mask: bool,
    pub title_search_mask: bool,
    pub commands: Vec<HdmvCommand>,
}

pub fn movie_objects(b: &[u8]) -> Option<Vec<MovieObject>> {
    if slice(b, 0, 4) != b"MOBJ" {
        return None;
    }
    let n = be16(b, 48) as usize;
    let mut o = 50;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n.min(10_000) {
        let flags = u8_at(b, o);
        let cmds = be16(b, o + 2) as usize;
        o += 4;
        let commands = (0..cmds).map(|i| [be32(b, o + 12 * i), be32(b, o + 12 * i + 4), be32(b, o + 12 * i + 8)]).collect();
        o += 12 * cmds;
        out.push(MovieObject { resume: flags & 0x80 != 0, menu_call_mask: flags & 0x40 != 0, title_search_mask: flags & 0x20 != 0, commands });
    }
    Some(out)
}

#[derive(Clone, Debug, Default)]
pub struct StreamInfo {
    pub pid: u16,
    pub coding: u8,
    /// Video: frame rate code; audio: sample rate code.
    pub rate: u8,
    pub format: u8,
    pub language: String,
}

#[derive(Clone, Debug, Default)]
pub struct PlayItem {
    /// Clip name ("00001"): `STREAM/00001.m2ts`.
    pub clip: String,
    /// In and out time (45 kHz).
    pub in_time: u32,
    pub out_time: u32,
    /// 0 none, 1 for `still_time` seconds, 2 infinite.
    pub still_mode: u8,
    pub still_time: u16,
    pub video: Vec<StreamInfo>,
    pub audio: Vec<StreamInfo>,
    pub pg: Vec<StreamInfo>,
    pub ig: Vec<StreamInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct Playlist {
    pub items: Vec<PlayItem>,
    /// Chapter marks: (play item, time in 45 kHz).
    pub marks: Vec<(u16, u32)>,
}

/// Frames per second of a video rate code.
pub fn video_fps(code: u8) -> Option<f64> {
    Some(match code {
        1 => 24_000.0 / 1001.0,
        2 => 24.0,
        3 => 25.0,
        4 => 30_000.0 / 1001.0,
        6 => 50.0,
        7 => 60_000.0 / 1001.0,
        _ => return None,
    })
}

impl PlayItem {
    pub fn fps(&self) -> Option<f64> {
        self.video.first().and_then(|v| video_fps(v.rate))
    }

    /// Frames between in and out time at `fps`.
    pub fn frames(&self, fps: f64) -> usize {
        (self.out_time.saturating_sub(self.in_time) as f64 / 45_000.0 * fps).round() as usize
    }
}

fn stream(b: &[u8], o: usize) -> (StreamInfo, usize) {
    // Stream entry: length, type, then the PID (type 1: in the play item's clip).
    let el = u8_at(b, o) as usize;
    let ty = u8_at(b, o + 1);
    let pid = match ty {
        1 => be16(b, o + 2),
        2 => be16(b, o + 4),
        3 | 4 => be16(b, o + 3),
        _ => 0,
    };
    let a = o + 1 + el;
    let al = u8_at(b, a) as usize;
    let coding = u8_at(b, a + 1);
    let mut s = StreamInfo { pid, coding, ..Default::default() };
    match coding {
        0x01 | 0x02 | 0x1B | 0xEA | 0x24 => {
            s.format = u8_at(b, a + 2) >> 4;
            s.rate = u8_at(b, a + 2) & 0x0F;
        }
        0x03 | 0x04 | 0x80..=0x86 | 0xA1 | 0xA2 => {
            s.format = u8_at(b, a + 2) >> 4;
            s.rate = u8_at(b, a + 2) & 0x0F;
            s.language = String::from_utf8_lossy(slice(b, a + 3, 3)).into_owned();
        }
        0x90 | 0x91 => s.language = String::from_utf8_lossy(slice(b, a + 2, 3)).into_owned(),
        0x92 => s.language = String::from_utf8_lossy(slice(b, a + 3, 3)).into_owned(),
        _ => {}
    }
    (s, a + 1 + al)
}

impl Playlist {
    pub fn parse(b: &[u8]) -> Option<Playlist> {
        if slice(b, 0, 4) != b"MPLS" {
            return None;
        }
        let pl = be32(b, 8) as usize;
        let marks_at = be32(b, 12) as usize;
        let n_items = be16(b, pl + 6) as usize;
        let mut items = Vec::with_capacity(n_items);
        let mut p = pl + 10;
        for _ in 0..n_items.min(1000) {
            let len = be16(b, p) as usize;
            let multi_angle = be16(b, p + 11) & 0x10 != 0;
            let mut it = PlayItem {
                clip: String::from_utf8_lossy(slice(b, p + 2, 5)).into_owned(),
                in_time: be32(b, p + 14),
                out_time: be32(b, p + 18),
                still_mode: u8_at(b, p + 31),
                still_time: be16(b, p + 32),
                ..Default::default()
            };
            let mut s = p + 34;
            if multi_angle {
                let n_angles = u8_at(b, s) as usize;
                s += 2 + 10 * n_angles.saturating_sub(1);
            }
            // STN table.
            let (nv, na, npg, nig, nsa, nsv) = (u8_at(b, s + 4), u8_at(b, s + 5), u8_at(b, s + 6), u8_at(b, s + 7), u8_at(b, s + 8), u8_at(b, s + 9));
            let mut o = s + 16;
            for (n, list) in [(nv, 0), (na, 1), (npg, 2), (nig, 3)] {
                for _ in 0..n {
                    let (st, next) = stream(b, o);
                    o = next;
                    match list {
                        0 => it.video.push(st),
                        1 => it.audio.push(st),
                        2 => it.pg.push(st),
                        _ => it.ig.push(st),
                    }
                }
            }
            let _ = (nsa, nsv);
            items.push(it);
            p += 2 + len;
        }
        let n_marks = be16(b, marks_at + 4) as usize;
        let marks = (0..n_marks.min(10_000))
            .filter_map(|i| {
                let m = marks_at + 6 + 14 * i;
                (u8_at(b, m + 1) == 1).then(|| (be16(b, m + 2), be32(b, m + 4)))
            })
            .collect();
        Some(Playlist { items, marks })
    }

    /// Frames per second (of the first play item's video).
    pub fn fps(&self) -> f64 {
        self.items.iter().find_map(PlayItem::fps).unwrap_or(25.0)
    }

    pub fn has_ig(&self) -> bool {
        self.items.iter().any(|i| !i.ig.is_empty())
    }
}

/// An audio stream's label ("AC-3 (eng)").
pub fn audio_label(s: &StreamInfo) -> String {
    let codec = match s.coding {
        0x80 => "LPCM",
        0x81 => "AC-3",
        0x82 => "DTS",
        0x83 => "TrueHD",
        0x84 | 0xA1 => "E-AC-3",
        0x85 | 0x86 | 0xA2 => "DTS-HD",
        0x03 | 0x04 => "MPEG",
        _ => "audio",
    };
    let lang = s.language.trim_matches(char::from(0)).trim();
    if lang.is_empty() { codec.to_string() } else { format!("{codec} ({lang})") }
}
