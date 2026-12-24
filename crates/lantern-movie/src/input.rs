//! What FFmpeg reads: a file by path, or any [`ByteSource`] through FFmpeg's custom I/O (a file
//! inside an ISO image, a DVD title's cells joined across VOB files).

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lantern_core::ByteSource;
use rsmpeg::avformat::{AVFormatContextInput, AVIOContextCustom};
use rsmpeg::avutil::AVMem;
use rsmpeg::ffi;

use crate::{MovieError, c_path};

/// Pins frame numbering to an outside table (a disc's cell or play item): frame 0 is the frame
/// at `start_pts` (stream time base), and the stream has `frames` frames. Without it both come
/// from the container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clip {
    pub start_pts: Option<i64>,
    pub frames: Option<usize>,
}

#[derive(Clone)]
enum Kind {
    File(PathBuf),
    Bytes(Arc<dyn ByteSource>),
}

/// A movie to open: a file, or bytes from elsewhere.
#[derive(Clone)]
pub struct Input {
    kind: Kind,
    pub clip: Option<Clip>,
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Input({}{})", self.name(), if self.clip.is_some() { ", clipped" } else { "" })
    }
}

impl Input {
    pub fn file(path: &Path) -> Input {
        Input { kind: Kind::File(path.to_path_buf()), clip: None }
    }

    pub fn bytes(source: Arc<dyn ByteSource>) -> Input {
        Input { kind: Kind::Bytes(source), clip: None }
    }

    pub fn with_clip(mut self, clip: Clip) -> Input {
        self.clip = Some(clip);
        self
    }

    /// The file, if this is one.
    pub fn path(&self) -> Option<&Path> {
        match &self.kind {
            Kind::File(p) => Some(p),
            Kind::Bytes(_) => None,
        }
    }

    /// For messages.
    pub fn name(&self) -> String {
        match &self.kind {
            Kind::File(p) => p.display().to_string(),
            Kind::Bytes(b) => b.name(),
        }
    }

    /// Up to the first `n` bytes.
    pub(crate) fn head(&self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        let got = match &self.kind {
            Kind::File(p) => {
                use std::io::Read;
                let mut f = std::fs::File::open(p)?;
                let mut at = 0;
                while at < n {
                    match f.read(&mut buf[at..])? {
                        0 => break,
                        k => at += k,
                    }
                }
                at
            }
            Kind::Bytes(b) => b.read_at(0, &mut buf)?,
        };
        buf.truncate(got);
        Ok(buf)
    }

    pub(crate) fn exists(&self) -> bool {
        match &self.kind {
            Kind::File(p) => p.exists(),
            Kind::Bytes(_) => true,
        }
    }
}

impl From<&Path> for Input {
    fn from(p: &Path) -> Input {
        Input::file(p)
    }
}

impl From<&PathBuf> for Input {
    fn from(p: &PathBuf) -> Input {
        Input::file(p)
    }
}

impl From<PathBuf> for Input {
    fn from(p: PathBuf) -> Input {
        Input::file(&p)
    }
}

impl From<&Input> for Input {
    fn from(i: &Input) -> Input {
        i.clone()
    }
}

/// An opened input. The custom I/O context (if any) must outlive the format context, so it is
/// dropped after it (field order).
pub(crate) struct Format {
    ctx: AVFormatContextInput,
    _io: Option<AVIOContextCustom>,
}

impl Deref for Format {
    type Target = AVFormatContextInput;
    fn deref(&self) -> &AVFormatContextInput {
        &self.ctx
    }
}

impl DerefMut for Format {
    fn deref_mut(&mut self) -> &mut AVFormatContextInput {
        &mut self.ctx
    }
}

/// FFmpeg's read buffer for byte sources: big enough that a network read is not a round trip per
/// MPEG pack.
const IO_BUFFER: usize = 256 * 1024;

fn custom_io(source: Arc<dyn ByteSource>) -> AVIOContextCustom {
    let pos = Arc::new(AtomicU64::new(0));
    let (rpos, spos, rsrc, ssrc) = (pos.clone(), pos, source.clone(), source);
    let read = Box::new(move |_: &mut Vec<u8>, buf: &mut [u8]| -> i32 {
        let p = rpos.load(Ordering::Relaxed);
        match rsrc.read_at(p, buf) {
            Ok(0) => ffi::AVERROR_EOF,
            Ok(n) => {
                rpos.store(p + n as u64, Ordering::Relaxed);
                n as i32
            }
            Err(_) => ffi::AVERROR(ffi::EIO),
        }
    });
    let seek = Box::new(move |_: &mut Vec<u8>, offset: i64, whence: i32| -> i64 {
        let len = ssrc.len() as i64;
        let to = match whence & !(ffi::AVSEEK_FORCE as i32) {
            w if w == ffi::AVSEEK_SIZE as i32 => return len,
            0 => offset,
            1 => spos.load(Ordering::Relaxed) as i64 + offset,
            2 => len + offset,
            _ => return -1,
        };
        if to < 0 {
            return -1;
        }
        spos.store(to as u64, Ordering::Relaxed);
        to
    });
    AVIOContextCustom::alloc_context(AVMem::new(IO_BUFFER), false, Vec::new(), Some(read), None, Some(seek))
}

/// Open `input`; with `analyse`, also run FFmpeg's stream analysis (needed on the first open of
/// a file to know its streams; reopens skip it).
pub(crate) fn open(input: &Input, analyse: bool) -> Result<Format, MovieError> {
    crate::ffmpeg()?;
    if !input.exists() {
        return Err(MovieError::NotFound);
    }
    let (url, mut io) = match &input.kind {
        Kind::File(p) => (Some(c_path(p)?), None),
        Kind::Bytes(b) => (None, Some(custom_io(b.clone()))),
    };
    // SAFETY: a fresh context; `pb` is set before opening (FFmpeg then marks it custom I/O and
    // never closes it); on failure FFmpeg frees the context and leaves it null.
    let mut ctx = unsafe { ffi::avformat_alloc_context() };
    if ctx.is_null() {
        return Err(MovieError::Open("out of memory".into()));
    }
    if let Some(io) = io.as_mut() {
        unsafe { (*ctx).pb = io.as_mut_ptr() };
    }
    let url_ptr = url.as_ref().map_or(std::ptr::null(), |u| u.as_ptr());
    let r = unsafe { ffi::avformat_open_input(&mut ctx, url_ptr, std::ptr::null(), std::ptr::null_mut()) };
    let Some(ctx) = std::ptr::NonNull::new(ctx).filter(|_| r >= 0) else {
        return Err(MovieError::Open(format!("{}: {}", input.name(), crate::error_text(r))));
    };
    // SAFETY: an opened input context; the wrapper closes it on drop (before `io`).
    let mut ctx = unsafe { AVFormatContextInput::from_raw(ctx) };
    if analyse {
        // SAFETY: an opened input context.
        let r = unsafe { ffi::avformat_find_stream_info(ctx.as_mut_ptr(), std::ptr::null_mut()) };
        if r < 0 {
            return Err(MovieError::Open(format!("{}: {}", input.name(), crate::error_text(r))));
        }
    }
    Ok(Format { ctx, _io: io })
}
