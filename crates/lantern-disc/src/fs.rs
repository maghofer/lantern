//! A disc's files: from a folder (a copied disc, `VIDEO_TS` / `BDMV` beside each other) or from
//! an ISO image (UDF, else ISO 9660), read in place.
//!
//! Paths inside a disc use `/` and are matched without regard to case (`VIDEO_TS/VTS_01_1.VOB`).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern_core::{ByteSource, FileBytes};
use parking::Mutex;

use crate::{iso9660, udf};

/// A tiny mutex wrapper, so the crate needs no dependency for it.
mod parking {
    pub struct Mutex<T>(std::sync::Mutex<T>);
    impl<T> Mutex<T> {
        pub fn new(v: T) -> Self {
            Mutex(std::sync::Mutex::new(v))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}

/// A directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Where the entry is in the image (file systems' own reference); unused for folders.
    pub(crate) node: Node,
}

/// An image file system's reference to a file or directory.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum Node {
    #[default]
    None,
    /// UDF: the ICB (file entry) as a partition reference and logical block.
    Udf { part: u16, lbn: u32 },
    /// ISO 9660: the extent (sector, length).
    Iso { sector: u32, len: u32 },
}

/// Where a file's bytes are in an image: extents (byte offset in the image, length), or the
/// bytes themselves (UDF files small enough to be embedded in their entry).
pub(crate) enum Data {
    Extents(Vec<(u64, u64)>),
    Embedded(Vec<u8>),
}

/// A file system inside an image.
pub(crate) trait ImageFs: Send + Sync {
    fn root(&self) -> Node;
    fn list(&self, dir: &Node) -> io::Result<Vec<Entry>>;
    fn data(&self, file: &Node) -> io::Result<Data>;
    fn label(&self) -> String;
}

enum Kind {
    /// A folder; `flat`: it holds the `VIDEO_TS` files itself (a DVD copied without its
    /// `VIDEO_TS` folder), so `VIDEO_TS/x` is `x` in it.
    Folder { root: PathBuf, flat: bool },
    Image { image: Arc<dyn ByteSource>, fs: Box<dyn ImageFs>, dirs: Mutex<HashMap<String, Arc<Vec<Entry>>>> },
}

/// The files of a disc.
pub struct DiscFs {
    kind: Kind,
    /// The folder or image this was opened from.
    pub origin: PathBuf,
}

impl DiscFs {
    /// The disc in `folder` (the folder holding `VIDEO_TS` or `BDMV`).
    pub fn folder(folder: &Path) -> DiscFs {
        DiscFs { kind: Kind::Folder { root: folder.to_path_buf(), flat: false }, origin: folder.to_path_buf() }
    }

    /// A folder holding a DVD's `VIDEO_TS` files directly (`VIDEO_TS.IFO`, `VTS_01_1.VOB`, ...),
    /// seen as a disc with them in `VIDEO_TS`.
    pub fn flat_video_ts(folder: &Path) -> DiscFs {
        DiscFs { kind: Kind::Folder { root: folder.to_path_buf(), flat: true }, origin: folder.to_path_buf() }
    }

    /// Where disc path `path` is in a folder disc.
    fn local(root: &Path, flat: bool, path: &str) -> io::Result<PathBuf> {
        let path = path.trim_matches('/');
        if !flat {
            return Ok(root.join(path));
        }
        match path.split_once('/').unwrap_or((path, "")) {
            (first, rest) if first.eq_ignore_ascii_case("VIDEO_TS") => Ok(root.join(rest)),
            // Nothing else is on such a disc.
            _ => Err(io::Error::new(io::ErrorKind::NotFound, format!("{path} is not on the disc"))),
        }
    }

    /// The disc in the ISO image `path`. Reads its volume descriptors.
    pub fn image(path: &Path) -> io::Result<DiscFs> {
        let image: Arc<dyn ByteSource> = Arc::new(FileBytes::open(path)?);
        let fs = Self::image_fs(&image)?;
        Ok(DiscFs { kind: Kind::Image { image, fs, dirs: Mutex::new(HashMap::new()) }, origin: path.to_path_buf() })
    }

    /// An image in any byte source (tests).
    pub fn image_bytes(image: Arc<dyn ByteSource>, origin: &Path) -> io::Result<DiscFs> {
        let fs = Self::image_fs(&image)?;
        Ok(DiscFs { kind: Kind::Image { image, fs, dirs: Mutex::new(HashMap::new()) }, origin: origin.to_path_buf() })
    }

    fn image_fs(image: &Arc<dyn ByteSource>) -> io::Result<Box<dyn ImageFs>> {
        match udf::Udf::open(image.clone()) {
            Ok(u) => Ok(Box::new(u)),
            Err(udf_err) => match iso9660::Iso9660::open(image.clone()) {
                Ok(i) => Ok(Box::new(i)),
                Err(_) => Err(io::Error::new(io::ErrorKind::InvalidData, format!("not a disc image (no UDF or ISO 9660 file system: {udf_err})"))),
            },
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self.kind, Kind::Image { .. })
    }

    /// The volume label of an image ("" for folders).
    pub fn label(&self) -> String {
        match &self.kind {
            Kind::Folder { .. } => String::new(),
            Kind::Image { fs, .. } => fs.label(),
        }
    }

    /// The entries of directory `dir` ("" for the root).
    pub fn list(&self, dir: &str) -> io::Result<Arc<Vec<Entry>>> {
        match &self.kind {
            Kind::Folder { root, flat } => {
                let mut out = Vec::new();
                if *flat && dir.trim_matches('/').is_empty() {
                    out.push(Entry { name: "VIDEO_TS".into(), is_dir: true, size: 0, node: Node::None });
                    return Ok(Arc::new(out));
                }
                for e in std::fs::read_dir(Self::local(root, *flat, dir)?)? {
                    let e = e?;
                    let md = e.metadata()?;
                    out.push(Entry { name: e.file_name().to_string_lossy().into_owned(), is_dir: md.is_dir(), size: md.len(), node: Node::None });
                }
                out.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(Arc::new(out))
            }
            Kind::Image { fs, dirs, .. } => {
                let key = dir.trim_matches('/').to_ascii_uppercase();
                if let Some(d) = dirs.lock().get(&key) {
                    return Ok(d.clone());
                }
                let node = if key.is_empty() {
                    fs.root()
                } else {
                    let e = self.entry(&key)?;
                    if !e.is_dir {
                        return Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{dir} is not a directory")));
                    }
                    e.node
                };
                let mut list = fs.list(&node)?;
                list.sort_by(|a, b| a.name.cmp(&b.name));
                let list = Arc::new(list);
                dirs.lock().insert(key, list.clone());
                Ok(list)
            }
        }
    }

    /// The entry at `path`.
    fn entry(&self, path: &str) -> io::Result<Entry> {
        let path = path.trim_matches('/');
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        self.list(dir)?
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{path} is not on the disc")))
    }

    /// Is there a file or directory at `path`?
    pub fn exists(&self, path: &str) -> bool {
        match &self.kind {
            Kind::Folder { root, flat } => Self::local(root, *flat, path).is_ok_and(|p| p.exists()),
            Kind::Image { .. } => self.entry(path).is_ok(),
        }
    }

    /// The size of the file at `path`.
    pub fn size(&self, path: &str) -> io::Result<u64> {
        match &self.kind {
            Kind::Folder { root, flat } => Ok(std::fs::metadata(Self::local(root, *flat, path)?)?.len()),
            Kind::Image { .. } => Ok(self.entry(path)?.size),
        }
    }

    /// The file at `path`, for reading at any offset.
    pub fn open(&self, path: &str) -> io::Result<Arc<dyn ByteSource>> {
        match &self.kind {
            Kind::Folder { root, flat } => Ok(Arc::new(FileBytes::open(&Self::local(root, *flat, path)?)?)),
            Kind::Image { image, fs, .. } => {
                let e = self.entry(path)?;
                if e.is_dir {
                    return Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{path} is a directory")));
                }
                let name = format!("{}:{}", self.origin.display(), path);
                Ok(match fs.data(&e.node)? {
                    Data::Embedded(b) => Arc::new(lantern_core::MemBytes { data: Arc::new(b), name }),
                    Data::Extents(x) => {
                        let parts = x.into_iter().map(|(o, l)| Part { source: image.clone(), start: o, len: l }).collect();
                        Arc::new(Concat::new(parts, name))
                    }
                })
            }
        }
    }

    /// The whole file at `path`.
    pub fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let f = self.open(path)?;
        let mut buf = vec![0u8; f.len() as usize];
        f.read_exact_at(0, &mut buf)?;
        Ok(buf)
    }
}

/// A byte range of a source.
#[derive(Clone)]
pub struct Part {
    pub source: Arc<dyn ByteSource>,
    pub start: u64,
    pub len: u64,
}

/// Byte ranges joined into one source (a file in several extents; a DVD cell across VOBs).
pub struct Concat {
    parts: Vec<Part>,
    /// Offset of each part in the joined bytes.
    offsets: Vec<u64>,
    len: u64,
    name: String,
}

impl Concat {
    pub fn new(parts: Vec<Part>, name: String) -> Concat {
        let mut offsets = Vec::with_capacity(parts.len());
        let mut len = 0;
        for p in &parts {
            offsets.push(len);
            len += p.len;
        }
        Concat { parts, offsets, len, name }
    }
}

impl ByteSource for Concat {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        if pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let i = self.offsets.partition_point(|&o| o <= pos) - 1;
        let p = &self.parts[i];
        let within = pos - self.offsets[i];
        let n = (buf.len() as u64).min(p.len - within) as usize;
        let got = p.source.read_at(p.start + within, &mut buf[..n])?;
        if got == 0 {
            // The part is shorter than its table said (a truncated VOB): end here.
            return Ok(0);
        }
        Ok(got)
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::MemBytes;

    #[test]
    fn concat_reads_across_parts() {
        let m: Arc<dyn ByteSource> = Arc::new(MemBytes { data: Arc::new((0..100u8).collect()), name: "m".into() });
        let c = Concat::new(
            vec![Part { source: m.clone(), start: 10, len: 5 }, Part { source: m.clone(), start: 50, len: 3 }, Part { source: m, start: 0, len: 2 }],
            "c".into(),
        );
        assert_eq!(c.len(), 10);
        let mut b = [0u8; 10];
        c.read_exact_at(0, &mut b).unwrap();
        assert_eq!(b, [10, 11, 12, 13, 14, 50, 51, 52, 0, 1]);
        let mut b = [0u8; 4];
        c.read_exact_at(3, &mut b).unwrap();
        assert_eq!(b, [13, 14, 50, 51]);
        assert_eq!(c.read_at(10, &mut b).unwrap(), 0);
    }
}
