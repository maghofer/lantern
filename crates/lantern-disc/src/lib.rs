//! DVD-Video and Blu-ray discs, from a folder or an ISO image: their file systems, titles and
//! menus, and the navigation that ties them together (DVD VM, Blu-ray HDMV). Also Digital Cinema
//! Packages (folders): their playlists as titles, reels as segments ([`dcp`]). Pure Rust; video
//! and sound are decoded elsewhere (FFmpeg in `lantern-movie`) from the byte sources found here.
//!
//! Encrypted discs (CSS, AACS) and DCPs (KDM) are recognised and refused: Lantern does not decrypt.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern_core::ByteSource;

pub mod bd;
pub mod dcp;
pub mod dvd;
pub mod fs;
mod iso9660;
mod udf;
mod util;

pub use fs::{Concat, DiscFs, Entry, Part};

#[derive(Debug, thiserror::Error)]
pub enum DiscError {
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Format(String),
    #[error("{0} is encrypted ({1}); Lantern does not decrypt")]
    Encrypted(String, &'static str),
    #[error("{0} is not a DVD or Blu-ray")]
    NotADisc(String),
}

/// What the stream bytes of a segment are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// MPEG program stream (DVD VOBs).
    ProgramStream,
    /// MPEG transport stream with 4-byte timestamps (Blu-ray `.m2ts`).
    M2ts,
}

/// A piece of a title with its own timestamps: one or more DVD cells that run on, or one Blu-ray
/// play item. Decoded on its own; frames count on from the previous segment's.
#[derive(Clone)]
pub struct Segment {
    pub source: Arc<dyn ByteSource>,
    /// Frames, from the disc's tables.
    pub frames: usize,
    /// Presentation time (90 kHz) of the segment's first frame, if known from the tables.
    pub start_pts: Option<i64>,
    /// The disc's units in it (DVD cell indexes in their PGC; the Blu-ray play item index; the
    /// DCP reel).
    pub cells: Vec<usize>,
    /// The segment is this whole file (DCP reels): decoded from the path, so network files go
    /// through the SSD tier like any movie. `start_pts` is then in the file's edit units.
    pub file: Option<PathBuf>,
    /// Sound in a file of its own (DCP reels).
    pub sound: Option<SegmentSound>,
}

/// A segment's sound kept in a separate file.
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentSound {
    pub file: PathBuf,
    /// The file's time (seconds) at the segment's first frame.
    pub t0: f64,
}

impl std::fmt::Debug for Segment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Segment({}, {} frames, pts {:?}, cells {:?})", self.source.name(), self.frames, self.start_pts, self.cells)
    }
}

/// A title: one movie in Lantern.
#[derive(Clone, Debug)]
pub struct Title {
    /// The disc's number for it (DVD title, Blu-ray title or playlist; 0 for menus).
    pub number: usize,
    pub name: String,
    pub segments: Vec<Segment>,
    pub fps: f64,
    /// First frame of each chapter.
    pub chapters: Vec<usize>,
    /// Audio streams as the disc describes them.
    pub audio: Vec<String>,
    pub angles: u8,
}

impl Title {
    pub fn frames(&self) -> usize {
        self.segments.iter().map(|s| s.frames).sum()
    }

    pub fn container(&self) -> Container {
        if self.segments.first().is_some_and(|s| s.source.name().to_ascii_lowercase().contains(".m2ts")) { Container::M2ts } else { Container::ProgramStream }
    }

    /// "1:23:45" for the UI.
    pub fn duration_text(&self) -> String {
        let s = (self.frames() as f64 / self.fps.max(1.0)).round() as u64;
        if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
    }
}

/// What the player should do after a call into a disc's navigation ([`Nav`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Show the playing title ([`Nav::playing`]) from frame `from`, playing until frame `until`
    /// (inclusive), then call [`Nav::reached`].
    Play { from: usize, until: usize },
    /// Hold the current frame for this many seconds (`None`: until the user acts), then call
    /// [`Nav::still_over`].
    Still(Option<u16>),
    /// Only the button highlight changed.
    Highlight,
    /// Nothing more to play.
    Stopped,
    /// Nothing changed.
    Nothing,
}

/// Arrow keys on a menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// An RGBA picture placed at (x, y) in the video picture: menu buttons.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overlay {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Straight (not premultiplied) RGBA, row by row.
    pub rgba: Vec<u8>,
}

/// What is playing: a title (DVD program chain, Blu-ray playlist) as a movie.
#[derive(Clone, Debug)]
pub struct Playing {
    /// Identifies the movie: the same key needs no reopen.
    pub key: String,
    pub title: Arc<Title>,
    /// A menu (rather than a title).
    pub menu: bool,
}

/// A disc being navigated like a player does: DVD VM or Blu-ray HDMV. Does I/O: call it off the
/// UI thread.
pub enum Nav {
    Dvd(Box<dvd::vm::DvdNav>),
    Bluray(Box<bd::hdmv::BdNav>),
}

impl Nav {
    pub fn new(disc: &Disc) -> Option<Nav> {
        match (&disc.dvd, &disc.bluray) {
            (Some(d), _) => Some(Nav::Dvd(Box::new(dvd::vm::DvdNav::new(d.clone())))),
            (_, Some(b)) if b.hdmv() => Some(Nav::Bluray(Box::new(bd::hdmv::BdNav::new(b.clone())))),
            _ => None,
        }
    }

    /// Start as a player does: first play (usually ending in the main menu).
    pub fn start(&mut self) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.start(),
            Nav::Bluray(n) => n.start(),
        }
    }

    /// Open the main (title / top) menu, or with `root` a DVD title set's root menu.
    pub fn menu(&mut self, root: bool) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.menu(root),
            Nav::Bluray(n) => n.top_menu(),
        }
    }

    /// Play title `n` (the disc's title number).
    pub fn play_title(&mut self, n: usize) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(nav) => nav.play_title(n as u8),
            Nav::Bluray(nav) => nav.play_title(n),
        }
    }

    pub fn select(&mut self, dir: Dir) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.select(dir),
            Nav::Bluray(n) => n.select(dir),
        }
    }

    pub fn select_button(&mut self, b: u16) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.select_button(b as u8),
            Nav::Bluray(n) => n.select_button(b),
        }
    }

    /// The button at (x, y) in the picture.
    pub fn button_at(&self, x: f32, y: f32) -> Option<u16> {
        match self {
            Nav::Dvd(n) => n.button_at(x, y).map(u16::from),
            Nav::Bluray(n) => n.button_at(x, y),
        }
    }

    pub fn activate(&mut self) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.activate(),
            Nav::Bluray(n) => n.activate(),
        }
    }

    pub fn reached(&mut self) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.reached(),
            Nav::Bluray(n) => n.reached(),
        }
    }

    pub fn still_over(&mut self) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.still_over(),
            Nav::Bluray(n) => n.still_over(),
        }
    }

    pub fn seeked(&mut self, frame: usize) -> Result<Outcome, DiscError> {
        match self {
            Nav::Dvd(n) => n.seeked(frame),
            Nav::Bluray(n) => n.seeked(frame),
        }
    }

    pub fn playing(&self) -> Option<Playing> {
        match self {
            Nav::Dvd(n) => n.playing().map(|p| Playing { key: format!("dvd:{:?}:{}", p.domain, p.pgcn), title: p.title.clone(), menu: !matches!(p.domain, dvd::Domain::Title(_)) }),
            Nav::Bluray(n) => n.playing(),
        }
    }

    /// The menu buttons as they look now, if any are shown.
    pub fn overlay(&self) -> Option<Overlay> {
        match self {
            Nav::Dvd(n) => n.overlay(),
            Nav::Bluray(n) => n.overlay(),
        }
    }

    /// Are buttons shown?
    pub fn has_buttons(&self) -> bool {
        match self {
            Nav::Dvd(n) => n.selected().is_some(),
            Nav::Bluray(n) => n.has_buttons(),
        }
    }

    /// The buttons on screen: id and rectangle (x0, y0, x1, y1, exclusive) in picture pixels.
    pub fn buttons(&self) -> Vec<(u16, [f32; 4])> {
        match self {
            Nav::Dvd(n) => n.buttons().map_or(Vec::new(), |b| {
                b.highlight.buttons.iter().enumerate().map(|(i, k)| (i as u16 + 1, [k.x0 as f32, k.y0 as f32, k.x1 as f32 + 1.0, k.y1 as f32 + 1.0])).collect()
            }),
            Nav::Bluray(n) => n.button_rects(),
        }
    }

    /// The highlighted button.
    pub fn selected_button(&self) -> Option<u16> {
        match self {
            Nav::Dvd(n) => n.selected().map(u16::from),
            Nav::Bluray(n) => n.selected_button(),
        }
    }

    pub fn location(&self) -> String {
        match self {
            Nav::Dvd(n) => n.location(),
            Nav::Bluray(n) => n.location(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscKind {
    Dvd,
    Bluray,
    /// A Digital Cinema Package folder.
    Dcp,
}

/// An opened disc.
pub struct Disc {
    pub fs: Arc<DiscFs>,
    pub kind: DiscKind,
    pub dvd: Option<Arc<dvd::Dvd>>,
    pub bluray: Option<Arc<bd::Bluray>>,
    pub dcp: Option<Arc<dcp::Dcp>>,
}

/// Is `path` probably a disc (no I/O beyond what the name tells)? `.iso` files, `VIDEO_TS` and
/// `BDMV` folders, and the files that name a disc (`VIDEO_TS.IFO`, `index.bdmv`, a DCP's
/// `ASSETMAP`).
pub fn looks_like_disc(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    ext == "iso" || name == "video_ts" || name == "bdmv" || name == "video_ts.ifo" || name == "index.bdmv" || dcp::is_dcp_file_name(&name)
}

/// A folder holding the `VIDEO_TS` files themselves, not in a `VIDEO_TS` folder (a copied DVD).
fn is_flat_video_ts(p: &Path) -> bool {
    !p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("VIDEO_TS")) && (p.join("VIDEO_TS.IFO").is_file() || p.join("VIDEO_TS.BUP").is_file())
}

/// The folder or image holding a disc, for `path`: an `.iso`, a folder with `VIDEO_TS` or `BDMV`
/// in it, such a folder itself, a folder with the `VIDEO_TS` files directly in it, a DCP folder,
/// or a file that names one of these (`VIDEO_TS.IFO`, `index.bdmv`, `ASSETMAP`, a DCP's CPL).
/// Does I/O (existence checks).
pub fn find_root(path: &Path) -> Option<PathBuf> {
    let is_disc_dir = |p: &Path| p.join("VIDEO_TS").join("VIDEO_TS.IFO").is_file() || p.join("BDMV").join("index.bdmv").is_file() || p.join("VIDEO_TS").join("VIDEO_TS.BUP").is_file();
    if path.is_file() {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if ext == "iso" {
            return Some(path.to_path_buf());
        }
        // The asset map or an XML file (CPL, PKL) of a DCP; its track files open as movies.
        if (dcp::is_dcp_file_name(&name) || ext == "xml")
            && let Some(dir) = path.parent().filter(|d| dcp::is_dcp_dir(d))
        {
            return Some(dir.to_path_buf());
        }
        // A file inside VIDEO_TS or BDMV (or deeper in BDMV).
        if let Some(root) = path.ancestors().skip(1).take(3).find(|p| is_disc_dir(p)) {
            return Some(root.to_path_buf());
        }
        // The IFO of a DVD copied without its VIDEO_TS folder (its VOBs still open as movies).
        return path.parent().filter(|d| (ext == "ifo" || ext == "bup") && is_flat_video_ts(d)).map(Path::to_path_buf);
    }
    if is_disc_dir(path) || dcp::is_dcp_dir(path) {
        return Some(path.to_path_buf());
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if (name == "video_ts" || name == "bdmv") && let Some(parent) = path.parent().filter(|p| is_disc_dir(p)) {
        return Some(parent.to_path_buf());
    }
    is_flat_video_ts(path).then(|| path.to_path_buf())
}

impl Disc {
    /// Open the disc at `path` (see [`find_root`]). Reads its tables.
    pub fn open(path: &Path) -> Result<Disc, DiscError> {
        let root = find_root(path).ok_or_else(|| DiscError::NotADisc(path.display().to_string()))?;
        if root.is_dir() && dcp::is_dcp_dir(&root) {
            let d = dcp::Dcp::open(&root)?;
            if d.encrypted() {
                return Err(DiscError::Encrypted(root.display().to_string(), "DCP, needs a KDM"));
            }
            return Ok(Disc { fs: Arc::new(DiscFs::folder(&root)), kind: DiscKind::Dcp, dvd: None, bluray: None, dcp: Some(Arc::new(d)) });
        }
        let fs = if root.is_file() {
            DiscFs::image(&root).map_err(|e| DiscError::Io(format!("{}: {e}", root.display())))?
        } else if is_flat_video_ts(&root) {
            DiscFs::flat_video_ts(&root)
        } else {
            DiscFs::folder(&root)
        };
        Self::from_fs(Arc::new(fs))
    }

    pub fn from_fs(fs: Arc<DiscFs>) -> Result<Disc, DiscError> {
        let name = fs.origin.display().to_string();
        if fs.exists("BDMV/index.bdmv") {
            if fs.exists("AACS") || fs.exists("BDMV/AACS") {
                return Err(DiscError::Encrypted(name, "AACS"));
            }
            let bd = bd::Bluray::open(fs.clone())?;
            return Ok(Disc { fs, kind: DiscKind::Bluray, dvd: None, bluray: Some(Arc::new(bd)), dcp: None });
        }
        if fs.exists("VIDEO_TS/VIDEO_TS.IFO") || fs.exists("VIDEO_TS/VIDEO_TS.BUP") {
            let dvd = dvd::Dvd::open(fs.clone())?;
            if dvd.scrambled() {
                return Err(DiscError::Encrypted(name, "CSS"));
            }
            return Ok(Disc { fs, kind: DiscKind::Dvd, dvd: Some(Arc::new(dvd)), bluray: None, dcp: None });
        }
        Err(DiscError::NotADisc(name))
    }

    /// A name for the disc: the volume label, else the folder or image name.
    pub fn name(&self) -> String {
        let label = self.fs.label();
        if !label.is_empty() {
            return label;
        }
        self.fs.origin.file_stem().map_or_else(|| self.fs.origin.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    /// The playable titles.
    pub fn titles(&self) -> Vec<Title> {
        match (&self.dvd, &self.bluray, &self.dcp) {
            (Some(d), _, _) => d.titles(),
            (_, Some(b), _) => b.titles(),
            (_, _, Some(c)) => c.titles(),
            _ => Vec::new(),
        }
    }

    /// Does the disc have menus Lantern can run?
    pub fn has_menus(&self) -> bool {
        match (&self.dvd, &self.bluray) {
            (Some(d), _) => !d.vmg.menus.is_empty() || d.vts.iter().any(|v| !v.menus.is_empty()),
            (_, Some(b)) => b.hdmv(),
            _ => false,
        }
    }
}
