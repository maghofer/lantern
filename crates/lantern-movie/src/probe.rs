//! Probe a movie: container, the first video stream, audio streams, colour, timecode and tags.

use lantern_core::{Metadata, Timecode};
use rsmpeg::avformat::AVFormatContextInput;
use rsmpeg::ffi;

use crate::{MovieError, text};

/// What a movie file holds (the video stream shown, audio streams, tags).
#[derive(Clone, Debug, Default)]
pub struct MovieInfo {
    /// Container, e.g. "QuickTime / MOV".
    pub container: String,
    /// Duration in seconds, if the container knows it.
    pub duration: Option<f64>,
    pub bit_rate: Option<i64>,
    pub video: Option<VideoInfo>,
    pub audio: Vec<AudioInfo>,
    /// Start timecode: the `timecode` tag of the container, the video stream or a `tmcd` track.
    pub timecode: Option<Timecode>,
    /// Everything for the metadata panel (all tags, per stream).
    pub metadata: Metadata,
}

#[derive(Clone, Debug, Default)]
pub struct VideoInfo {
    pub stream: usize,
    /// FFmpeg codec name, e.g. "prores", "dnxhd", "h264".
    pub codec: String,
    pub codec_long: String,
    pub profile: Option<String>,
    pub width: u32,
    pub height: u32,
    /// FFmpeg pixel format, e.g. "yuv422p10le".
    pub pixel_format: String,
    /// Bits per component of the pixel format.
    pub bit_depth: u8,
    /// Frame rate as a fraction (from the stream's average or real base rate).
    pub frame_rate: Option<(i32, i32)>,
    /// Frames in the stream (from the container; else estimated from duration x rate).
    pub frame_count: Option<i64>,
    pub frame_count_estimated: bool,
    pub pixel_aspect: f64,
    /// "progressive", "top field first", ...
    pub field_order: String,
    pub color_matrix: String,
    pub color_range: String,
    pub color_primaries: String,
    pub color_transfer: String,
}

#[derive(Clone, Debug, Default)]
pub struct AudioInfo {
    pub stream: usize,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    /// e.g. "stereo", "5.1(side)".
    pub layout: String,
    pub bits: u32,
    pub language: Option<String>,
    /// One short name per channel, e.g. "FL", "FR", "LFE"; "1", "2", ... when the file does not
    /// say which channel is which.
    pub channel_names: Vec<String>,
}

impl VideoInfo {
    pub fn fps(&self) -> Option<f64> {
        self.frame_rate.filter(|r| r.1 != 0).map(|r| r.0 as f64 / r.1 as f64)
    }
}

/// Read a movie's header (and enough packets for FFmpeg to know its streams). Blocks on I/O.
pub fn probe(input: impl Into<crate::Input>) -> Result<MovieInfo, MovieError> {
    let info = probe_media(input)?;
    if info.video.is_none() {
        return Err(MovieError::NoVideo);
    }
    Ok(info)
}

/// [`probe`] for any media file, sound files without a picture too. Blocks on I/O.
pub fn probe_media(input: impl Into<crate::Input>) -> Result<MovieInfo, MovieError> {
    let ctx = crate::input::open(&input.into(), true)?;
    from_context(&ctx)
}

/// [`probe`] on a file FFmpeg has already opened (audio-only files too).
pub(crate) fn from_context(ctx: &AVFormatContextInput) -> Result<MovieInfo, MovieError> {
    let mut info = MovieInfo::default();
    let mut md = Metadata::default();
    let mut timecodes: Vec<String> = Vec::new();

    // SAFETY: plain reads of fields of a valid, opened format context and its streams.
    unsafe {
        let iformat = &*ctx.iformat;
        info.container = text(iformat.long_name);
        let g = "File";
        md.push(g, "Format", format!("{} ({})", info.container, text(iformat.name)));
        if ctx.duration > 0 {
            info.duration = Some(ctx.duration as f64 / ffi::AV_TIME_BASE as f64);
            md.push(g, "Duration", format!("{:.3} s", info.duration.unwrap_or(0.0)));
        }
        if ctx.bit_rate > 0 {
            info.bit_rate = Some(ctx.bit_rate);
            md.push(g, "Bit rate", format!("{:.1} Mbit/s", ctx.bit_rate as f64 / 1e6));
        }
        for (k, v) in tags(ctx.metadata) {
            if k == "timecode" {
                timecodes.push(v.clone());
            }
            md.push("Tags", intern(&k), v);
        }

        for (i, s) in ctx.streams().iter().enumerate() {
            let par = &*s.codecpar;
            let stream_tags = tags(s.metadata);
            for (k, v) in &stream_tags {
                if k == "timecode" {
                    timecodes.push(v.clone());
                }
            }
            match par.codec_type {
                ffi::AVMEDIA_TYPE_VIDEO if info.video.is_none() && s.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 == 0 => {
                    let v = video_info(i, s, par, ctx.duration);
                    push_video(&mut md, &v);
                    info.video = Some(v);
                }
                ffi::AVMEDIA_TYPE_AUDIO => {
                    let a = audio_info(i, par, &stream_tags);
                    md.push(intern(&format!("Audio {}", info.audio.len() + 1)), "Stream", format!(
                        "{}, {} Hz, {} ({} ch){}",
                        a.codec,
                        a.sample_rate,
                        a.layout,
                        a.channels,
                        a.language.as_deref().map(|l| format!(", {l}")).unwrap_or_default()
                    ));
                    info.audio.push(a);
                }
                t => {
                    let kind = text(ffi::av_get_media_type_string(t));
                    let name = text(ffi::avcodec_get_name(par.codec_id));
                    let tag = fourcc(par.codec_tag);
                    md.push("Streams", intern(&format!("#{i}")), format!("{kind} {name}{}", if tag.is_empty() { String::new() } else { format!(" ({tag})") }));
                }
            }
            for (k, v) in stream_tags {
                md.push(intern(&format!("Stream #{i} tags")), intern(&k), v);
            }
        }
    }
    let fps = info.video.as_ref().and_then(VideoInfo::fps);
    info.timecode = timecodes.iter().find_map(|t| parse_timecode(t, fps));
    if let Some(tc) = info.timecode {
        md.push("Video", "Start timecode", tc.to_string());
    }
    info.metadata = md;
    Ok(info)
}

/// All entries of an FFmpeg dictionary.
unsafe fn tags(dict: *mut ffi::AVDictionary) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut e: *const ffi::AVDictionaryEntry = std::ptr::null();
    loop {
        // SAFETY: iterating a valid (or null) dictionary with an empty key and IGNORE_SUFFIX.
        e = unsafe { ffi::av_dict_get(dict, c"".as_ptr(), e, ffi::AV_DICT_IGNORE_SUFFIX as i32) };
        if e.is_null() {
            break;
        }
        // SAFETY: entries hold valid NUL-terminated key and value.
        let (k, v) = unsafe { (text((*e).key), text((*e).value)) };
        out.push((k, v));
    }
    out
}

/// `format_duration` (AV_TIME_BASE units) estimates the frame count when the stream has no duration
/// of its own (MKV).
unsafe fn video_info(stream: usize, s: &ffi::AVStream, par: &ffi::AVCodecParameters, format_duration: i64) -> VideoInfo {
    // SAFETY: FFmpeg name lookups return static strings (or null).
    unsafe {
        let pix = par.format as ffi::AVPixelFormat;
        let desc = ffi::av_pix_fmt_desc_get(pix);
        let bit_depth = if desc.is_null() { 0 } else { (*desc).comp[0].depth as u8 };
        let rate = [s.avg_frame_rate, s.r_frame_rate].into_iter().find(|r| r.num > 0 && r.den > 0).map(|r| (r.num, r.den));
        let profile = ffi::avcodec_profile_name(par.codec_id, par.profile);
        let mut frame_count = (s.nb_frames > 0).then_some(s.nb_frames);
        let mut estimated = false;
        let secs = if s.duration > 0 {
            s.duration as f64 * s.time_base.num as f64 / s.time_base.den as f64
        } else {
            format_duration.max(0) as f64 / ffi::AV_TIME_BASE as f64
        };
        if frame_count.is_none()
            && let Some((n, d)) = rate
            && secs > 0.0
        {
            frame_count = Some((secs * n as f64 / d as f64).round() as i64);
            estimated = true;
        }
        let sar = [par.sample_aspect_ratio, s.sample_aspect_ratio].into_iter().find(|r| r.num > 0 && r.den > 0);
        VideoInfo {
            stream,
            codec: text(ffi::avcodec_get_name(par.codec_id)),
            codec_long: {
                let d = ffi::avcodec_descriptor_get(par.codec_id);
                if d.is_null() { String::new() } else { text((*d).long_name) }
            },
            profile: (!profile.is_null()).then(|| text(profile)),
            width: par.width.max(0) as u32,
            height: par.height.max(0) as u32,
            pixel_format: text(ffi::av_get_pix_fmt_name(pix)),
            bit_depth,
            frame_rate: rate,
            frame_count,
            frame_count_estimated: estimated,
            pixel_aspect: sar.map_or(1.0, |r| r.num as f64 / r.den as f64),
            field_order: match par.field_order {
                ffi::AV_FIELD_PROGRESSIVE => "progressive",
                ffi::AV_FIELD_TT | ffi::AV_FIELD_TB => "top field first",
                ffi::AV_FIELD_BB | ffi::AV_FIELD_BT => "bottom field first",
                _ => "unknown",
            }
            .into(),
            color_matrix: text(ffi::av_color_space_name(par.color_space)),
            color_range: text(ffi::av_color_range_name(par.color_range)),
            color_primaries: text(ffi::av_color_primaries_name(par.color_primaries)),
            color_transfer: text(ffi::av_color_transfer_name(par.color_trc)),
        }
    }
}

unsafe fn audio_info(stream: usize, par: &ffi::AVCodecParameters, tags: &[(String, String)]) -> AudioInfo {
    let mut buf = [0u8; 128];
    // SAFETY: describe writes a NUL-terminated string into the buffer; name lookups are static.
    let layout = unsafe { ffi::av_channel_layout_describe(&par.ch_layout, buf.as_mut_ptr() as *mut _, buf.len()) };
    let layout = if layout > 0 { text(buf.as_ptr() as *const _) } else { String::new() };
    AudioInfo {
        stream,
        // SAFETY: static name lookup.
        codec: unsafe { text(ffi::avcodec_get_name(par.codec_id)) },
        sample_rate: par.sample_rate.max(0) as u32,
        channels: par.ch_layout.nb_channels.max(0) as u32,
        layout,
        bits: par.bits_per_raw_sample.max(par.bits_per_coded_sample).max(0) as u32,
        language: tags.iter().find(|(k, _)| k == "language").map(|(_, v)| v.clone()).filter(|l| l != "und"),
        // SAFETY: a valid channel layout of an opened stream.
        channel_names: unsafe { channel_names(&par.ch_layout) },
    }
}

/// Short names of a layout's channels ("FL", "FR", ...), or their numbers when the layout does
/// not name them.
pub(crate) unsafe fn channel_names(layout: &ffi::AVChannelLayout) -> Vec<String> {
    let n = layout.nb_channels.max(0) as u32;
    if layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC {
        return (1..=n).map(|i| i.to_string()).collect();
    }
    (0..n)
        .map(|i| {
            let mut buf = [0u8; 32];
            // SAFETY: a valid layout; the name is written NUL-terminated into `buf`.
            unsafe {
                let ch = ffi::av_channel_layout_channel_from_index(layout, i);
                let len = ffi::av_channel_name(buf.as_mut_ptr() as *mut _, buf.len(), ch);
                let name = if len > 0 { text(buf.as_ptr() as *const _) } else { String::new() };
                if name.is_empty() || name == "NONE" || name.starts_with("USR") { (i + 1).to_string() } else { name }
            }
        })
        .collect()
}

fn push_video(md: &mut Metadata, v: &VideoInfo) {
    let g = "Video";
    let codec = match &v.profile {
        Some(p) => format!("{} ({p})", v.codec_long),
        None => v.codec_long.clone(),
    };
    md.push(g, "Codec", format!("{codec} [{}]", v.codec));
    md.push(g, "Size", format!("{} x {}", v.width, v.height));
    md.push(g, "Pixel format", format!("{} ({}-bit)", v.pixel_format, v.bit_depth));
    if let (Some(r), Some(f)) = (v.frame_rate, v.fps()) {
        md.push(g, "Frame rate", if r.1 == 1 { format!("{f:.3} fps") } else { format!("{f:.3} fps ({}/{})", r.0, r.1) });
    }
    if let Some(n) = v.frame_count {
        md.push(g, "Frames", if v.frame_count_estimated { format!("about {n} (estimated)") } else { n.to_string() });
    }
    if v.pixel_aspect != 1.0 {
        md.push(g, "Pixel aspect", format!("{:.4}", v.pixel_aspect));
    }
    md.push(g, "Field order", v.field_order.clone());
    md.push(g, "Colour", format!("matrix {}, range {}, primaries {}, transfer {}", v.color_matrix, v.color_range, v.color_primaries, v.color_transfer));
}

/// "01:00:00:00" or drop-frame "01:00:00;00" (frames beyond the rate are rejected).
fn parse_timecode(s: &str, fps: Option<f64>) -> Option<Timecode> {
    let parts: Vec<&str> = s.trim().split([':', ';', '.']).collect();
    let [h, m, sec, f] = parts.as_slice() else { return None };
    let n = |x: &str| x.parse::<u8>().ok();
    let (h, m, sec, f) = (n(h)?, n(m)?, n(sec)?, n(f)?);
    if m >= 60 || sec >= 60 || fps.is_some_and(|r| f as f64 >= r.ceil()) {
        return None;
    }
    Some(Timecode::new(h, m, sec, f))
}

fn fourcc(tag: u32) -> String {
    let b = tag.to_le_bytes();
    if tag == 0 || !b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
        return String::new();
    }
    String::from_utf8_lossy(&b).trim().to_string()
}

/// Metadata keys must be `'static`; tag names are not. Each distinct name is leaked once.
fn intern(s: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = names.get(s) {
        return n;
    }
    let n: &'static str = Box::leak(s.to_owned().into_boxed_str());
    names.insert(n);
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecodes() {
        assert_eq!(parse_timecode("01:02:03:04", Some(25.0)), Some(Timecode::new(1, 2, 3, 4)));
        assert_eq!(parse_timecode("10:00:00;02", Some(29.97)), Some(Timecode::new(10, 0, 0, 2)));
        assert_eq!(parse_timecode("01:00:00:25", Some(25.0)), None);
        assert_eq!(parse_timecode("garbage", None), None);
    }

    #[test]
    fn fourccs() {
        assert_eq!(fourcc(u32::from_le_bytes(*b"tmcd")), "tmcd");
        assert_eq!(fourcc(0), "");
    }
}
