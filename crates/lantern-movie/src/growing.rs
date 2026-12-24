//! MXF files that are still being written (a scanner recording a reel).
//!
//! While an MXF is written, its header usually says "open" or "incomplete", there is no footer
//! yet, and the durations in the header are 0, unknown, or the final value written in advance.
//! FFmpeg takes the frame count from those durations, so it reports too many frames (a
//! cut-short copy of a finished ARRISCAN file: all 73 635) or none at all (durations 0: it then
//! decodes nothing).
//!
//! For essence with a **constant size per frame** (CBE: the ARRISCAN XT pads every ProRes frame
//! to the same size, 516 608 bytes in a 1K HQ file) the frames there are known from the file
//! size alone: `(size - essence start) / frame size`. [`MxfLayout`] reads the header (a few KB)
//! once to learn the essence start, the frame size and where the durations are; [`GrowingMxf`]
//! then shows FFmpeg the file cut to its whole frames, with those durations set to that count.
//! When the file grows, a new view is made. The file itself is only read, never written.
//!
//! Variable-size essence (VBE) has no such shortcut: [`MxfLayout::edit_unit`] is `None`.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use lantern_core::ByteSource;

/// The header is read in steps of this size until the first frame's bytes are reached.
const HEAD_STEP: usize = 256 * 1024;
/// Give up on headers larger than this (no MXF seen comes close; a 2K DCP's is ~20 KB).
const HEAD_MAX: usize = 16 * 1024 * 1024;

const UL: [u8; 4] = [0x06, 0x0e, 0x2b, 0x34];

/// Local tags patched in the view.
const TAG_DURATION: u16 = 0x0202;
const TAG_CONTAINER_DURATION: u16 = 0x3002;
const TAG_INDEX_DURATION: u16 = 0x3F0D;
const TAG_EDIT_UNIT_BYTES: u16 = 0x3F05;

/// Partition status (the 15th byte of a partition pack's key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionStatus {
    OpenIncomplete,
    ClosedIncomplete,
    OpenComplete,
    ClosedComplete,
    Other(u8),
}

impl PartitionStatus {
    fn from_byte(b: u8) -> PartitionStatus {
        match b {
            1 => Self::OpenIncomplete,
            2 => Self::ClosedIncomplete,
            3 => Self::OpenComplete,
            4 => Self::ClosedComplete,
            b => Self::Other(b),
        }
    }
}

/// What the header of an MXF says about its layout.
#[derive(Clone, Debug)]
pub struct MxfLayout {
    /// The header partition's status: anything but closed and complete means the writer has not
    /// finished the file (or never went back to update its header).
    pub status: PartitionStatus,
    /// Offset of the footer partition, if the header knows it (0 while it is written).
    pub footer: u64,
    /// Offset of the first frame's bytes (everything before is header).
    pub essence_start: u64,
    /// Bytes per frame, when every frame has the same size (CBE).
    pub edit_unit: Option<u64>,
    /// The frame count the header gives (the index's duration), if any.
    pub declared: Option<i64>,
    /// The header bytes, `0..essence_start`.
    head: Vec<u8>,
    /// Where the durations are in `head`: (offset of the 8-byte value, its value).
    durations: Vec<(usize, i64)>,
    /// Where the partition packs are in `head` (offset of the key).
    partitions: Vec<usize>,
    /// The first key of every frame (a system item or the picture element).
    first_key: [u8; 16],
}

fn ber(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    if first < 0x80 {
        return Some((first as u64, 1));
    }
    let n = (first & 0x7f) as usize;
    if n == 0 || n > 8 || b.len() < 1 + n {
        return None;
    }
    Some((b[1..=n].iter().fold(0u64, |a, &x| a << 8 | x as u64), 1 + n))
}

fn is_partition(k: &[u8]) -> bool {
    k[..4] == UL && k[4..13] == [0x02, 0x05, 0x01, 0x01, 0x0d, 0x01, 0x02, 0x01, 0x01] && (2..=4).contains(&k[13])
}

/// A generic container element: a system item (`..02 05 01 01 0d 01 03 01 04..`, also with
/// local sets `02 43`/`02 53`) or an essence element (`..01 02 01 01 0d 01 03 01..`).
fn is_essence(k: &[u8]) -> bool {
    k[..4] == UL && k[8..12] == [0x0d, 0x01, 0x03, 0x01] && matches!(k[4], 0x01 | 0x02)
}

fn is_index_segment(k: &[u8]) -> bool {
    k[..4] == UL && k[4] == 0x02 && k[5] == 0x53 && k[8..14] == [0x0d, 0x01, 0x02, 0x01, 0x01, 0x10]
}

/// A header metadata set (local tags with 2-byte lengths).
fn is_metadata_set(k: &[u8]) -> bool {
    k[..4] == UL && k[4] == 0x02 && k[5] == 0x53 && k[8..12] == [0x0d, 0x01, 0x01, 0x01]
}

/// Walk the local tags of a set: `f(tag, offset of the value within `v`, value)`.
fn local_tags(v: &[u8], mut f: impl FnMut(u16, usize, &[u8])) {
    let mut i = 0;
    while i + 4 <= v.len() {
        let tag = u16::from_be_bytes([v[i], v[i + 1]]);
        let len = u16::from_be_bytes([v[i + 2], v[i + 3]]) as usize;
        let at = i + 4;
        if at + len > v.len() {
            return;
        }
        f(tag, at, &v[at..at + len]);
        i = at + len;
    }
}

fn be(b: &[u8]) -> i64 {
    b.iter().fold(0i64, |a, &x| a << 8 | x as i64)
}

impl MxfLayout {
    /// Read the header of `source`. `Ok(None)`: not an MXF, or no frame found after its header.
    pub fn read(source: &dyn ByteSource) -> io::Result<Option<MxfLayout>> {
        let mut head = Vec::new();
        loop {
            let want = (head.len() + HEAD_STEP).min(HEAD_MAX);
            let at = head.len();
            head.resize(want, 0);
            let n = source.read_at(at as u64, &mut head[at..])?;
            head.truncate(at + n);
            match Self::parse(&head) {
                Parse::Done(l) => return Ok(Some(*l)),
                Parse::NotMxf => return Ok(None),
                Parse::More if n == 0 || head.len() >= HEAD_MAX => return Ok(None),
                Parse::More => {}
            }
        }
    }

    fn parse(b: &[u8]) -> Parse {
        if b.len() < 16 || !is_partition(&b[..16]) || b[13] != 2 {
            return if b.len() < 16 { Parse::More } else { Parse::NotMxf };
        }
        let status = PartitionStatus::from_byte(b[14]);
        let mut footer = 0;
        let mut partitions = Vec::new();
        let mut durations = Vec::new();
        let mut edit_unit = None;
        let mut declared = None;
        let mut at = 0usize;
        loop {
            if at + 17 > b.len() {
                return Parse::More;
            }
            let key = &b[at..at + 16];
            if key[..4] != UL {
                return Parse::NotMxf;
            }
            let Some((len, n)) = ber(&b[at + 16..]) else { return Parse::More };
            let v = at + 16 + n;
            if is_essence(key) {
                let mut first_key = [0u8; 16];
                first_key.copy_from_slice(key);
                return Parse::Done(Box::new(MxfLayout {
                    status,
                    footer,
                    essence_start: at as u64,
                    edit_unit,
                    declared,
                    head: b[..at].to_vec(),
                    durations,
                    partitions,
                    first_key,
                }));
            }
            let end = v as u64 + len;
            if end > b.len() as u64 {
                return Parse::More;
            }
            let value = &b[v..end as usize];
            if is_partition(key) {
                partitions.push(at);
                if at == 0 && value.len() >= 32 {
                    footer = be(&value[24..32]) as u64;
                }
            } else if is_index_segment(key) {
                local_tags(value, |tag, o, x| match tag {
                    TAG_EDIT_UNIT_BYTES if x.len() == 4 && be(x) > 0 => edit_unit = Some(be(x) as u64),
                    TAG_INDEX_DURATION if x.len() == 8 => {
                        let d = be(x);
                        if d > 0 {
                            declared = Some(declared.map_or(d, |p: i64| p.max(d)));
                        }
                        durations.push((v + o, d));
                    }
                    _ => {}
                });
            } else if is_metadata_set(key) {
                local_tags(value, |tag, o, x| {
                    if matches!(tag, TAG_DURATION | TAG_CONTAINER_DURATION) && x.len() == 8 {
                        durations.push((v + o, be(x)));
                    }
                });
            }
            at = end as usize;
        }
    }

    /// Has the writer finished the file, `len` bytes long now? (The header is closed and
    /// complete, and the footer it points to is there.)
    pub fn finished(&self, len: u64) -> bool {
        self.status == PartitionStatus::ClosedComplete && self.footer > self.essence_start && self.footer < len
    }

    /// Learn the frame size from the frames themselves when the header has no index saying it:
    /// walk the first frame's elements until its first key comes round again, then check the
    /// same key starts the frame after. Needs two whole frames in the file.
    pub fn measure_edit_unit(&mut self, source: &dyn ByteSource) -> io::Result<()> {
        if self.edit_unit.is_some() {
            return Ok(());
        }
        let mut at = self.essence_start;
        let mut buf = [0u8; 25];
        for i in 0..64 {
            let n = source.read_at(at, &mut buf)?;
            if n < 17 {
                return Ok(());
            }
            if i > 0 && buf[..16] == self.first_key {
                let unit = at - self.essence_start;
                if self.key_at(source, self.essence_start + 2 * unit)? || source.len() < self.essence_start + 3 * unit {
                    self.edit_unit = Some(unit);
                }
                return Ok(());
            }
            if buf[..4] != UL {
                return Ok(());
            }
            let Some((len, k)) = ber(&buf[16..n]) else { return Ok(()) };
            at += 16 + k as u64 + len;
        }
        Ok(())
    }

    /// Does a frame start at `pos` (its first key is there)?
    fn key_at(&self, source: &dyn ByteSource, pos: u64) -> io::Result<bool> {
        let mut k = [0u8; 16];
        Ok(source.read_at(pos, &mut k)? == 16 && k == self.first_key)
    }

    /// Whole frames in a file of `len` bytes (CBE only). Checks that the last of them starts
    /// where it should, so a file whose frames are not all the same size (or that has a partition
    /// in between) is not miscounted: `None` then.
    pub fn frames_in(&self, source: &dyn ByteSource, len: u64) -> io::Result<Option<usize>> {
        let Some(unit) = self.edit_unit.filter(|&u| u > 0) else { return Ok(None) };
        let end = if self.footer > self.essence_start { len.min(self.footer) } else { len };
        let n = end.saturating_sub(self.essence_start) / unit;
        if n > 0 && !self.key_at(source, self.essence_start + (n - 1) * unit)? {
            return Ok(None);
        }
        Ok(Some(n as usize))
    }

    /// The header as FFmpeg should see it with `frames` frames: the picture's durations and the
    /// index's set to `frames`, partitions closed and complete with no footer. The picture's
    /// durations are those equal to the index's duration (or, without one, the most common
    /// value: a writer may fill in the final count in advance), and any that are 0 or unknown.
    /// Sound tracks counted in samples keep theirs (FFmpeg reads only the picture here).
    fn patched_head(&self, frames: usize) -> Vec<u8> {
        let mut h = self.head.clone();
        let target = self.declared.or_else(|| {
            let mut counts: Vec<(i64, usize)> = Vec::new();
            for &(_, d) in self.durations.iter().filter(|(_, d)| *d > 0) {
                match counts.iter_mut().find(|(v, _)| *v == d) {
                    Some(c) => c.1 += 1,
                    None => counts.push((d, 1)),
                }
            }
            counts.into_iter().max_by_key(|&(_, n)| n).map(|(v, _)| v)
        });
        for &(o, d) in &self.durations {
            if d <= 0 || Some(d) == target {
                h[o..o + 8].copy_from_slice(&(frames as i64).to_be_bytes());
            }
        }
        for &p in &self.partitions {
            h[p + 14] = 4;
            if let Some((_, n)) = ber(&h[p + 16..]) {
                let v = p + 16 + n;
                if v + 32 <= h.len() {
                    h[v + 24..v + 32].fill(0);
                }
            }
        }
        h
    }
}

enum Parse {
    Done(Box<MxfLayout>),
    More,
    NotMxf,
}

/// An MXF being written, as FFmpeg should see it: cut to its whole frames, the header saying
/// that many. A [`ByteSource`] for [`crate::Input::bytes`].
pub struct GrowingMxf {
    file: File,
    path: PathBuf,
    head: Vec<u8>,
    len: u64,
    frames: usize,
}

impl GrowingMxf {
    /// A view of `path` with its first `frames` frames.
    pub fn new(path: &Path, layout: &MxfLayout, frames: usize) -> io::Result<GrowingMxf> {
        let unit = layout.edit_unit.ok_or_else(|| io::Error::other("frames of varying size"))?;
        Ok(GrowingMxf {
            file: File::open(path)?,
            path: path.to_path_buf(),
            head: layout.patched_head(frames),
            len: layout.essence_start + frames as u64 * unit,
            frames,
        })
    }

    pub fn frames(&self) -> usize {
        self.frames
    }
}

/// Read at `pos` without moving a shared cursor.
pub(crate) fn read_file_at(file: &File, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, pos)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, pos)
    }
}

impl ByteSource for GrowingMxf {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        if pos >= self.len {
            return Ok(0);
        }
        let n = buf.len().min((self.len - pos) as usize);
        let buf = &mut buf[..n];
        let h = self.head.len() as u64;
        if pos < h {
            let k = n.min((h - pos) as usize);
            buf[..k].copy_from_slice(&self.head[pos as usize..pos as usize + k]);
            return Ok(k);
        }
        read_file_at(&self.file, pos, buf)
    }

    fn name(&self) -> String {
        self.path.display().to_string()
    }
}

/// A file as a [`ByteSource`] whose length is asked each time (it may be growing).
pub struct FileBytes {
    file: File,
    path: PathBuf,
}

impl FileBytes {
    pub fn open(path: &Path) -> io::Result<FileBytes> {
        Ok(FileBytes { file: File::open(path)?, path: path.to_path_buf() })
    }
}

impl ByteSource for FileBytes {
    fn len(&self) -> u64 {
        self.file.metadata().map_or(0, |m| m.len())
    }

    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        read_file_at(&self.file, pos, buf)
    }

    fn name(&self) -> String {
        self.path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes in memory.
    struct Mem(Vec<u8>);
    impl ByteSource for Mem {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
            let p = (pos as usize).min(self.0.len());
            let n = buf.len().min(self.0.len() - p);
            buf[..n].copy_from_slice(&self.0[p..p + n]);
            Ok(n)
        }
        fn name(&self) -> String {
            "mem".into()
        }
    }

    fn klv(out: &mut Vec<u8>, key: [u8; 16], value: &[u8]) {
        out.extend_from_slice(&key);
        out.push(0x83);
        out.extend_from_slice(&(value.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(value);
    }

    const HEADER: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x02, 0x05, 0x01, 0x01, 0x0d, 0x01, 0x02, 0x01, 0x01, 0x02, 0x01, 0x00];
    const INDEX: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x02, 0x53, 0x01, 0x01, 0x0d, 0x01, 0x02, 0x01, 0x01, 0x10, 0x01, 0x00];
    const SEQUENCE: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x02, 0x53, 0x01, 0x01, 0x0d, 0x01, 0x01, 0x01, 0x01, 0x01, 0x0f, 0x00];
    const SYSTEM: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x02, 0x05, 0x01, 0x01, 0x0d, 0x01, 0x03, 0x01, 0x04, 0x01, 0x01, 0x00];
    const PICTURE: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x01, 0x02, 0x01, 0x01, 0x0d, 0x01, 0x03, 0x01, 0x15, 0x01, 0x17, 0x00];

    /// An open, incomplete MXF like a scanner's while recording: header partition, a sequence
    /// with duration `dur`, an index segment (frame size if `cbe`), then `frames` frames of a
    /// system item and a picture of `pic` bytes, and `tail` bytes of a frame being written.
    fn mxf(dur: i64, cbe: bool, frames: usize, pic: usize, tail: usize) -> (Vec<u8>, u64) {
        let mut out = Vec::new();
        let mut part = vec![0u8; 88];
        part[24..32].copy_from_slice(&0u64.to_be_bytes()); // no footer yet
        klv(&mut out, HEADER, &part);
        let mut seq = Vec::new();
        seq.extend_from_slice(&[0x02, 0x02, 0x00, 0x08]);
        seq.extend_from_slice(&dur.to_be_bytes());
        klv(&mut out, SEQUENCE, &seq);
        let unit = (16 + 4 + 8) + (16 + 4 + pic) as u64;
        let mut idx = Vec::new();
        idx.extend_from_slice(&[0x3f, 0x0d, 0x00, 0x08]);
        idx.extend_from_slice(&dur.to_be_bytes());
        idx.extend_from_slice(&[0x3f, 0x05, 0x00, 0x04]);
        idx.extend_from_slice(&(if cbe { unit as u32 } else { 0 }).to_be_bytes());
        klv(&mut out, INDEX, &idx);
        let start = out.len() as u64;
        for i in 0..frames {
            klv(&mut out, SYSTEM, &(i as u64).to_be_bytes());
            klv(&mut out, PICTURE, &vec![i as u8; pic]);
        }
        let mut partial = Vec::new();
        klv(&mut partial, SYSTEM, &(frames as u64).to_be_bytes());
        klv(&mut partial, PICTURE, &vec![0; pic]);
        out.extend_from_slice(&partial[..tail.min(partial.len() - 1)]);
        (out, start)
    }

    #[test]
    fn counts_whole_frames_from_the_size() {
        let (bytes, start) = mxf(0, true, 10, 1000, 300);
        let src = Mem(bytes);
        let l = MxfLayout::read(&src).unwrap().expect("an MXF");
        assert_eq!(l.status, PartitionStatus::OpenIncomplete);
        assert_eq!(l.essence_start, start);
        assert_eq!(l.edit_unit, Some(28 + 1020));
        assert!(!l.finished(src.len()));
        assert_eq!(l.frames_in(&src, src.len()).unwrap(), Some(10));
    }

    #[test]
    fn measures_the_frame_size_without_an_index() {
        let (bytes, _) = mxf(0, false, 5, 700, 10);
        let src = Mem(bytes);
        let mut l = MxfLayout::read(&src).unwrap().unwrap();
        assert_eq!(l.edit_unit, None);
        l.measure_edit_unit(&src).unwrap();
        assert_eq!(l.edit_unit, Some(28 + 720));
        assert_eq!(l.frames_in(&src, src.len()).unwrap(), Some(5));
    }

    #[test]
    fn view_patches_durations_and_cuts_the_partial_frame() {
        let (bytes, start) = mxf(-1, true, 7, 500, 100);
        let dir = std::env::temp_dir().join(format!("lantern-growing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rec.mxf");
        std::fs::write(&path, &bytes).unwrap();
        let src = FileBytes::open(&path).unwrap();
        let l = MxfLayout::read(&src).unwrap().unwrap();
        let n = l.frames_in(&src, src.len()).unwrap().unwrap();
        assert_eq!(n, 7);
        let view = GrowingMxf::new(&path, &l, n).unwrap();
        assert_eq!(view.len(), start + 7 * (28 + 520));
        let mut head = vec![0u8; start as usize];
        view.read_exact_at(0, &mut head).unwrap();
        // Closed and complete; both durations say 7.
        assert_eq!(head[14], 4);
        let seven = 7i64.to_be_bytes();
        assert_eq!(head.windows(12).filter(|w| w[..4] == [0x02, 0x02, 0, 8] && w[4..] == seven).count(), 1);
        assert_eq!(head.windows(12).filter(|w| w[..4] == [0x3f, 0x0d, 0, 8] && w[4..] == seven).count(), 1);
        // The frames are the file's.
        let mut tail = vec![0u8; 100];
        view.read_exact_at(start + 28 + 20, &mut tail).unwrap();
        assert!(tail.iter().all(|&b| b == 0));
        let mut all = vec![0u8; (view.len() - start) as usize];
        view.read_exact_at(start, &mut all).unwrap();
        assert_eq!(&all[..], &bytes[start as usize..view.len() as usize]);
        drop((src, view));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_other_files() {
        assert!(MxfLayout::read(&Mem(b"RIFF....WAVEfmt nothing like an MXF at all".to_vec())).unwrap().is_none());
    }
}
