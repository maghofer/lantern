//! Movie files through FFmpeg. The only crate that touches FFmpeg; all `unsafe` FFmpeg code lives
//! here, behind a small safe API.
//!
//! FFmpeg is the LGPL shared build from `scripts\get-ffmpeg.ps1` (FFmpeg 8.1, DLLs next to the
//! executable). [`ffmpeg()`] checks the loaded DLLs once: a GPL or nonfree build is refused in
//! release builds, so a wrong DLL can't slip in.
//!
//! [`probe`] reads a movie's container, streams, colour, timecode and tags; [`MovieDecoder`]
//! decodes frame *n* into a [`lantern_core::RawImage`] in its native pixel format.

use std::ffi::{CStr, CString};
use std::path::Path;
use std::sync::OnceLock;

pub use audio::AudioDecoder;
pub use decode::{Hw, MovieDecoder, MovieMeta};
pub use growing::{FileBytes, GrowingMxf, MxfLayout, PartitionStatus};
pub use input::{Clip, Input};
pub use lantern_core::ByteSource;
pub use hw::{ready as hw_ready, unavailable as hw_unavailable, warm_up as hw_warm_up};
pub use probe::{AudioInfo, MovieInfo, VideoInfo, probe, probe_media};

mod audio;
mod decode;
mod growing;
mod hw;
mod input;
mod probe;
mod references;

#[derive(Debug, thiserror::Error)]
pub enum MovieError {
    #[error("file not found")]
    NotFound,
    #[error("FFmpeg cannot be used: {0}")]
    Ffmpeg(String),
    #[error("cannot open the movie: {0}")]
    Open(String),
    #[error("no video stream")]
    NoVideo,
    #[error("cannot decode: {0}")]
    Decode(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("frame {0} is not in the movie")]
    NoFrame(usize),
    #[error("cancelled")]
    Cancelled,
}

/// The FFmpeg in use: version and licence, as the DLLs report them.
#[derive(Clone, Debug)]
pub struct FfmpegInfo {
    pub version: String,
    pub license: String,
    pub configuration: String,
}

/// Check the loaded FFmpeg once (the first call loads the DLLs). Release builds refuse GPL and
/// nonfree builds; debug builds only warn, so a developer's local FFmpeg still works for tests.
pub fn ffmpeg() -> Result<&'static FfmpegInfo, MovieError> {
    static INFO: OnceLock<Result<FfmpegInfo, String>> = OnceLock::new();
    let r = INFO.get_or_init(|| {
        let text = |p: *const std::os::raw::c_char| if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() };
        // SAFETY: these return pointers to static strings inside the DLLs.
        let info = unsafe {
            rsmpeg::ffi::av_log_set_level(rsmpeg::ffi::AV_LOG_ERROR as i32);
            FfmpegInfo {
                version: text(rsmpeg::ffi::av_version_info()),
                license: text(rsmpeg::ffi::avcodec_license()),
                configuration: text(rsmpeg::ffi::avcodec_configuration()),
            }
        };
        match license_problem(&info) {
            Some(p) if !cfg!(debug_assertions) => Err(p),
            Some(p) => {
                eprintln!("[lantern] warning: {p} (allowed in debug builds only)");
                Ok(info)
            }
            None => Ok(info),
        }
    });
    r.as_ref().map_err(|e| MovieError::Ffmpeg(e.clone()))
}

/// Why this FFmpeg must not ship with Lantern, if it must not.
fn license_problem(info: &FfmpegInfo) -> Option<String> {
    let lic = info.license.to_ascii_lowercase();
    let cfg = &info.configuration;
    if lic.contains("nonfree") || cfg.contains("--enable-nonfree") {
        return Some(format!("FFmpeg {} is a nonfree build", info.version));
    }
    if lic.contains("gpl") && !lic.contains("lgpl") || cfg.contains("--enable-gpl") {
        return Some(format!("FFmpeg {} is a GPL build ({}); Lantern ships the LGPL build only", info.version, info.license));
    }
    None
}

/// Extensions opened as movies (lowercase).
pub const EXTENSIONS: &[&str] = &[
    "mov", "mxf", "mp4", "m4v", "mkv", "avi", "mts", "m2ts", "mpg", "mpeg", "webm", // the usual
    "vob", "m2v", "m1v", "ts", "m2t", "dv", "3gp", "wmv", "asf", "flv", "ogv", // DVD files, elementary MPEG, older formats
];

/// Is this a movie file, by extension (any case)? macOS `._` sidecars are not.
pub fn is_movie_path(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    !name.starts_with("._") && path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// A path as FFmpeg wants it (UTF-8).
fn c_path(path: &Path) -> Result<CString, MovieError> {
    let s = path.to_str().ok_or_else(|| MovieError::Open(format!("path is not valid Unicode: {}", path.display())))?;
    CString::new(s).map_err(|_| MovieError::Open("path contains a NUL character".into()))
}

/// FFmpeg's message for an error code.
fn error_text(code: i32) -> String {
    let mut buf = [0 as std::os::raw::c_char; 128];
    // SAFETY: writes a NUL-terminated message into `buf`.
    unsafe { rsmpeg::ffi::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    text(buf.as_ptr())
}

/// A C string from FFmpeg, or "" for null.
fn text(p: *const std::os::raw::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: FFmpeg returns NUL-terminated strings that outlive this call.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn licence_check() {
        let i = |license: &str, configuration: &str| FfmpegInfo { version: "8.1".into(), license: license.into(), configuration: configuration.into() };
        assert!(license_problem(&i("LGPL version 3 or later", "--enable-version3 --enable-shared")).is_none());
        assert!(license_problem(&i("GPL version 3 or later", "--enable-gpl")).is_some());
        assert!(license_problem(&i("nonfree and unredistributable", "--enable-nonfree")).is_some());
    }

    #[test]
    fn our_ffmpeg_is_lgpl() {
        let info = ffmpeg().expect("FFmpeg DLLs (run scripts\\get-ffmpeg.ps1)");
        assert!(license_problem(info).is_none(), "{info:?}");
        assert!(info.version.starts_with("n8.") || info.version.starts_with("8."), "{}", info.version);
    }

    #[test]
    fn movie_paths() {
        assert!(is_movie_path(Path::new("a.MOV")));
        assert!(is_movie_path(Path::new(r"Z:\x\clip.mxf")));
        assert!(!is_movie_path(Path::new("._clip.mov")));
        assert!(!is_movie_path(Path::new("a.dpx")));
        assert!(is_movie_path(Path::new(r"VIDEO_TS\VTS_01_1.VOB")) && is_movie_path(Path::new("dvd.m2v")));
    }
}
