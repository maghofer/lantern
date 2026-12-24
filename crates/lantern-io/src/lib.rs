//! Image readers.
//!
//! Every format module turns file bytes into a [`lantern_core::RawImage`]. DPX and uncompressed
//! TIFF keep the file bytes as they are (zero-copy); compressed formats are decoded on the CPU
//! into a buffer that the GPU unpacks like any other layout. New formats are added as a module
//! plus a line in [`decode_keep_file`].
//!
//! Files on local drives are read unbuffered with several requests in flight (2–3x faster on
//! NVMe, see `unbuffered.rs`); files on network drives use buffered reads, which were as fast or
//! faster there.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use lantern_core::RawImage;

pub mod cri;
pub mod dpx;
pub mod exr;
mod exif;
pub mod jpeg;
mod ljpeg;
pub mod png;
pub mod tiff;
pub mod webp;
#[cfg(windows)]
mod unbuffered;

#[cfg(windows)]
pub use unbuffered::is_network_path;

/// Is `path` on a network drive? (Only Windows can tell; elsewhere: no.)
#[cfg(not(windows))]
pub fn is_network_path(_path: &Path) -> bool {
    false
}

/// A whole file in memory: its bytes are `buf[start..]`. `start` is non-zero when the file was
/// read into a sector-aligned position (unbuffered reads); the buffer then becomes the frame's
/// storage as it is.
#[derive(Debug)]
pub struct FileBytes {
    pub buf: Vec<u8>,
    pub start: usize,
}

/// The file bytes, e.g. for the SSD cache.
impl AsRef<[u8]> for FileBytes {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl FileBytes {
    pub fn from_vec(buf: Vec<u8>) -> Self {
        Self { buf, start: 0 }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }

    /// Drop everything after the first `len` bytes of the file.
    pub fn truncate(&mut self, len: usize) {
        self.buf.truncate(self.start + len);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IoError {
    #[error("file not found")]
    NotFound,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("not a {0} file")]
    BadMagic(&'static str),
    #[error("file is truncated (need {need} bytes, have {have})")]
    Truncated { need: usize, have: usize },
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("unknown file type")]
    UnknownFormat,
    #[error("read cancelled")]
    Cancelled,
}

/// Extensions this build opens (lowercase), e.g. for the open dialog.
pub const EXTENSIONS: &[&str] = &["dpx", "exr", "tif", "tiff", "png", "jpg", "jpeg", "webp", "cri"];

/// Formats this build can open, by extension (any case).
pub fn is_supported_extension(ext: &str) -> bool {
    EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// Can `name` be opened (a supported extension, and not a macOS `._` resource-fork sidecar)?
pub fn is_supported_name(name: &str) -> bool {
    !name.starts_with("._") && Path::new(name).extension().and_then(|e| e.to_str()).is_some_and(is_supported_extension)
}

/// Most threads one frame's CPU decode (compressed TIFF, EXR) may use; see [`set_decode_threads`].
static DECODE_THREADS: AtomicUsize = AtomicUsize::new(16);

/// Set how many threads one frame's CPU decode may use (at least 1; never more than the CPU has).
///
/// The loader decodes several frames at once, so playback gains from more threads per frame
/// (4 loader threads, 4K PIZ EXR: 23 fps with 4, 34 fps with 16). But while the window and GPU
/// start, a first EXR decode on 8 threads delayed them by ~150 ms (4 threads: no delay), so the
/// app keeps this low until its window is up.
pub fn set_decode_threads(n: usize) {
    DECODE_THREADS.store(n.max(1), Ordering::Relaxed);
}

/// Threads to use for `work` independent pieces of one frame.
pub(crate) fn decode_threads(work: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    DECODE_THREADS.load(Ordering::Relaxed).min(cores).min(work).max(1)
}

/// Files are read in chunks of this size, and cancellation is checked between chunks. One 4K DPX
/// frame is about 13 chunks. Measured on 2.5 GbE SMB, 1 MB chunks did not make jumps faster
/// (Windows read-ahead dominates) but cost ~10% throughput, so 4 MB it is.
pub const READ_CHUNK: u64 = 4 << 20;

/// Read a whole image file.
pub fn read_image(path: &Path) -> Result<RawImage, IoError> {
    read_image_cancellable(path, &|| false)
}

/// Read a whole image file, giving up with [`IoError::Cancelled`] as soon as `cancelled()`
/// returns true (checked before every chunk).
pub fn read_image_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<RawImage, IoError> {
    decode(path, read_file_cancellable(path, cancelled)?)
}

/// Read a whole file, checking `cancelled()` as it goes: unbuffered on local drives, buffered
/// in [`READ_CHUNK`]s on network drives (or where unbuffered reads are not supported). The
/// buffer has a little spare capacity, so [`decode`] can pad it for the GPU without
/// reallocating.
pub fn read_file_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<FileBytes, IoError> {
    #[cfg(windows)]
    if !is_network_path(path)
        && let Some(f) = unbuffered::read(path, cancelled)?
    {
        return Ok(f);
    }
    read_file_buffered(path, cancelled).map(FileBytes::from_vec)
}

/// Buffered read in [`READ_CHUNK`]s, checking `cancelled()` before each.
pub fn read_file_buffered(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, IoError> {
    use std::io::Read;

    let not_found = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound { IoError::NotFound } else { IoError::Io(e) }
    };
    let mut file = std::fs::File::open(path).map_err(not_found)?;
    let len = file.metadata()?.len() as usize;
    // `read_to_end` appends into the spare capacity without zeroing it first.
    // A reused frame buffer when one fits: new memory is slow to fill on Windows.
    let mut bytes = lantern_core::buffers::take(len + 8);
    loop {
        if cancelled() {
            lantern_core::buffers::give(bytes);
            return Err(IoError::Cancelled);
        }
        if (&mut file).take(READ_CHUNK).read_to_end(&mut bytes)? == 0 {
            break;
        }
    }
    Ok(bytes)
}

/// Turn a file read into memory into a [`RawImage`]. The format is picked by the file's magic
/// bytes (all supported formats have one), so a wrong extension does not matter; `path` is only
/// used in messages. Zero-copy formats keep the buffer as the frame's storage (the file's bytes
/// are left unchanged, only padding is appended).
pub fn decode(path: &Path, file: FileBytes) -> Result<RawImage, IoError> {
    decode_keep_file(path, file).map(|(img, _)| img)
}

/// [`decode`], also returning the file bytes when the frame does not hold them (compressed
/// formats), so they can still be copied to the SSD cache without another read.
pub fn decode_keep_file(path: &Path, file: FileBytes) -> Result<(RawImage, Option<FileBytes>), IoError> {
    let b = file.bytes();
    if dpx::sniff(b) {
        let FileBytes { buf, start } = file;
        return dpx::decode_at(buf, start).map(|img| (img, None));
    }
    if tiff::sniff(b) {
        return tiff::decode(file);
    }
    let img = if exr::sniff(b) {
        exr::decode(b)
    } else if cri::sniff(b) {
        cri::decode(b)
    } else if png::sniff(b) {
        png::decode(b)
    } else if jpeg::sniff(b) {
        jpeg::decode(b)
    } else if webp::sniff(b) {
        webp::decode(b)
    } else {
        return Err(match other_format(b) {
            Some((name, exts)) => {
                // Say so when the name hides what the file is (a WebP or HEIC saved as ".jpg").
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                let named = if ext.is_empty() || exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) { String::new() } else { format!(" named .{ext}") };
                IoError::Unsupported(format!("this is a {name} file{named}; Lantern cannot open {name} yet"))
            }
            None => IoError::UnknownFormat,
        });
    }?;
    Ok((img, Some(file)))
}

/// Formats recognised by their magic bytes but not opened, with their usual extensions, so the
/// error can say what a file is.
fn other_format(b: &[u8]) -> Option<(&'static str, &'static [&'static str])> {
    let ftyp = |brands: &[&[u8; 4]]| b.len() >= 12 && &b[4..8] == b"ftyp" && brands.iter().any(|x| &b[8..12] == *x);
    Some(match b {
        _ if b.starts_with(b"GIF8") => ("GIF", &["gif"]),
        _ if b.starts_with(b"BM") && b.len() > 14 => ("BMP", &["bmp", "dib"]),
        _ if b.starts_with(b"8BPS") => ("Photoshop", &["psd", "psb"]),
        _ if b.starts_with(&[0x80, 0x2a, 0x5f, 0xd7]) || b.starts_with(&[0xd7, 0x5f, 0x2a, 0x80]) => ("Cineon", &["cin"]),
        _ if b.starts_with(&[0, 0, 0, 0x0c, b'j', b'P', b' ', b' ']) || b.starts_with(&[0xff, 0x4f, 0xff, 0x51]) => ("JPEG 2000", &["jp2", "j2k", "j2c", "jpx"]),
        _ if b.starts_with(&[0xff, 0x0a]) || b.starts_with(&[0, 0, 0, 0x0c, b'J', b'X', b'L', b' ']) => ("JPEG XL", &["jxl"]),
        _ if ftyp(&[b"heic", b"heix", b"mif1", b"msf1", b"hevc"]) => ("HEIC", &["heic", "heif", "hif"]),
        _ if ftyp(&[b"avif", b"avis"]) => ("AVIF", &["avif"]),
        _ if ftyp(&[b"qt  ", b"isom", b"mp41", b"mp42", b"M4V ", b"avc1", b"iso2", b"iso4", b"iso5", b"iso6"]) => ("MP4/MOV movie", &["mp4", "mov", "m4v"]),
        _ => return None,
    })
}

/// Widest and highest picture read, and the most bytes its pixels may take (offsets into them are
/// 32-bit). A damaged header can claim any size.
const MAX_SIDE: u64 = 1 << 16;
const MAX_PIXEL_BYTES: u64 = u32::MAX as u64;

/// How many bytes a picture of this size takes, if that is a size a picture can have.
pub(crate) fn pixel_bytes(w: u64, h: u64, bytes_per_pixel: u64) -> Result<usize, IoError> {
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w * h * bytes_per_pixel > MAX_PIXEL_BYTES {
        return Err(IoError::Unsupported(format!("the header says {w} x {h} pixels")));
    }
    Ok((w * h * bytes_per_pixel) as usize)
}

/// `len` zero bytes, or an error when there is not enough memory (`vec!` would end the program).
pub(crate) fn zeroed(len: usize) -> Result<Vec<u8>, IoError> {
    let no_room = || IoError::Unsupported(format!("not enough memory for a picture of {} MB", len >> 20));
    if len == 0 {
        return Ok(Vec::new());
    }
    let layout = std::alloc::Layout::array::<u8>(len).map_err(|_| no_room())?;
    // SAFETY: `layout` has a size above zero; the vector gets the same allocation, length and
    // capacity, all of it initialised.
    unsafe {
        let p = std::alloc::alloc_zeroed(layout);
        if p.is_null() { Err(no_room()) } else { Ok(Vec::from_raw_parts(p, len, len)) }
    }
}

/// The result of a decode thread; one that panicked is a file that cannot be decoded.
pub(crate) fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, Result<T, IoError>>) -> Result<T, IoError> {
    thread.join().unwrap_or_else(|_| Err(IoError::Unsupported("the decoder failed on it; the file may be damaged".into())))
}

/// Pad so `data()` is a multiple of 4 bytes and covers at least `need` bytes after `offset`.
pub(crate) fn pad_for_gpu(bytes: &mut Vec<u8>, offset: usize, need: usize) {
    let len = (bytes.len() - offset).max(need).next_multiple_of(4);
    bytes.resize(offset + len, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files with bytes changed at random, mostly in the header, cut off or not: an error or some
    /// picture, but no panic and no huge allocation.
    #[test]
    fn damaged_files_do_not_panic() {
        use lantern_core::{ChannelLayout, Packing, PixelLayout};
        let layout = PixelLayout::interleaved(16, 8, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(16, ChannelLayout::Rgb, 10, Packing::FilledA));
        let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
        let samples = [
            ("dpx", dpx::write(&opts, |_, _, _| 0)),
            ("tiff", tiff::tests::write_rgb16(37, 11, false).0),
            ("tiff deflate", tiff::tests::write_rgb16(37, 11, true).0),
            ("exr", exr::tests::sample()),
            ("cri", cri::tests::sample()),
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        for (name, good) in &samples {
            assert!(decode(Path::new(name), FileBytes::from_vec(good.clone())).is_ok(), "{name}");
            for _ in 0..DAMAGED_ROUNDS {
                let mut bad = good.clone();
                let changes: Vec<(usize, u8)> = (0..1 + random(4))
                    .map(|_| {
                        let at = if random(4) == 0 { random(bad.len()) } else { random(bad.len().min(900)) };
                        (at, [0, 1, 0x7f, 0x80, 0xff, random(256) as u8][random(6)])
                    })
                    .collect();
                for &(at, v) in &changes {
                    bad[at] = v;
                }
                let cut = if random(8) == 0 { random(bad.len()) } else { bad.len() };
                bad.truncate(cut);
                let r = std::panic::catch_unwind(|| decode(Path::new(name), FileBytes::from_vec(bad)).map(|img| img.byte_size()));
                assert!(r.is_ok(), "{name}: cut to {cut}, changed {changes:?}");
            }
        }
    }

    const DAMAGED_ROUNDS: usize = 3000;

    #[test]
    fn sizes_no_picture_has_are_refused() {
        assert_eq!(pixel_bytes(4096, 3112, 6).unwrap(), 4096 * 3112 * 6);
        for (w, h, b) in [(0, 10, 3), (1 << 20, 1, 3), (1, 1 << 31, 3), (65_536, 65_536, 2)] {
            assert!(pixel_bytes(w, h, b).is_err(), "{w} x {h}");
        }
        assert_eq!(zeroed(3).unwrap(), [0; 3]);
        assert!(zeroed(0).unwrap().is_empty());
        assert!(zeroed(1 << 60).is_err());
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lantern-io-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reads_files_of_awkward_sizes_exactly() {
        let dir = temp_dir("sizes");
        let mb = 1 << 20;
        for size in [0, 1, 4095, 4096, 4097, 5 * mb + 123, 16 * mb, 16 * mb + 4096 + 7] {
            let data: Vec<u8> = (0..size).map(|i| (i * 7 + i / 4096) as u8).collect();
            let path = dir.join(format!("f{size}.bin"));
            std::fs::write(&path, &data).unwrap();
            let f = read_file_cancellable(&path, &|| false).unwrap();
            assert_eq!(f.bytes(), &data[..], "size {size}");
            assert!(f.buf.capacity() >= f.buf.len() + 4, "room for GPU padding");
            #[cfg(windows)]
            assert_eq!((f.buf.as_ptr() as usize + f.start) % 4096, 0, "local reads are sector aligned");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_and_cancelled() {
        let dir = temp_dir("cancel");
        assert!(matches!(read_file_cancellable(&dir.join("nope.dpx"), &|| false), Err(IoError::NotFound)));
        let path = dir.join("big.bin");
        std::fs::write(&path, vec![1u8; 20 << 20]).unwrap();
        assert!(matches!(read_file_cancellable(&path, &|| true), Err(IoError::Cancelled)));
        assert!(matches!(read_file_buffered(&path, &|| true), Err(IoError::Cancelled)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dpx_read_from_disk_matches_in_memory_decode() {
        let dir = temp_dir("dpx");
        let bytes = include_bytes!("../tests/fixtures/arriscan_rgba12_packed_be.dpx");
        let path = dir.join("frame.0001.dpx");
        std::fs::write(&path, bytes).unwrap();
        let from_disk = read_image(&path).unwrap();
        let in_memory = dpx::decode(bytes.to_vec()).unwrap();
        assert_eq!(from_disk.info, in_memory.info);
        assert_eq!(from_disk.data(), in_memory.data());
        assert_eq!(from_disk.file_bytes(), &bytes[..]);
        assert_eq!(from_disk.data_offset - from_disk.file_start, 8192);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn supported_names() {
        for ok in ["a.dpx", "B.TIF", "c.tiff", "d.Png", "e.jpg", "f.JPEG", "scan.0001.tif", "Cintel_C0002_00086821.cri"] {
            assert!(is_supported_name(ok), "{ok}");
        }
        for no in ["._a.dpx", "a.mxf", "a", "a.mov", "tif"] {
            assert!(!is_supported_name(no), "{no}");
        }
    }

    #[test]
    fn format_comes_from_the_bytes_not_the_extension() {
        let dpx = include_bytes!("../tests/fixtures/arriscan_rgba12_packed_be.dpx");
        let img = decode(Path::new("misnamed.png"), FileBytes::from_vec(dpx.to_vec())).unwrap();
        assert_eq!(img.info.layout.bit_depth, 12);
        assert!(matches!(decode(Path::new("x.dpx"), FileBytes::from_vec(b"not an image".to_vec())), Err(IoError::UnknownFormat)));
    }

    #[test]
    fn unopenable_formats_are_named() {
        let msg = |name: &str, bytes: &[u8]| match decode(Path::new(name), FileBytes::from_vec(bytes.to_vec())) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("{name} opened"),
        };
        let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
        assert_eq!(msg("photo.jpg", heic), "unsupported: this is a HEIC file named .jpg; Lantern cannot open HEIC yet");
        assert_eq!(msg("photo.heic", heic), "unsupported: this is a HEIC file; Lantern cannot open HEIC yet");
        assert!(msg("a.gif", b"GIF89a....").contains("GIF file;"));
        assert_eq!(msg("x.jpg", b"nothing known"), "unknown file type");
    }

    #[test]
    fn webp_named_jpg_opens() {
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp).encode(&[10, 20, 30, 40, 50, 60], 2, 1, image_webp::ColorType::Rgb8).unwrap();
        let img = decode(Path::new("saved_from_web.jpg"), FileBytes::from_vec(webp)).unwrap();
        assert_eq!(img.info.metadata.get("File", "Format"), Some("WebP"));
        assert!(is_supported_name("a.WEBP"));
    }

    #[test]
    fn local_paths_are_not_network() {
        assert!(!is_network_path(Path::new(r"C:\Windows")));
        #[cfg(windows)]
        assert!(is_network_path(Path::new(r"\\server\share\x.dpx")));
    }
}
