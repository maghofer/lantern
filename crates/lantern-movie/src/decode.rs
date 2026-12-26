//! Decode frame *n* of a movie's video stream into a [`RawImage`] in its native pixel format.
//!
//! One [`MovieDecoder`] per loader thread (FFmpeg contexts are not shared). Frame numbers count
//! from 0 in presentation order. The frame index comes from the container (MOV and MXF carry one);
//! without it, frames are found by timestamp from the frame rate. This step handles intra-frame
//! codecs (ProRes, DNxHR, MJPEG, ...): one packet is one frame, so seeking to a frame is exact and
//! sequential reads need no seek at all.
//!
//! Decoded planes are copied as they are (no `swscale`) into one buffer with FFmpeg's line sizes,
//! described as a planar [`PixelLayout`]; the GPU converts Y'CbCr to RGB.

use std::sync::Arc;

use lantern_core::{ChannelLayout, ImageInfo, Packing, PixelLayout, Planar, PlanarColor, Range, RawImage, Transfer, YuvMatrix};
use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avutil::AVFrame;
use rsmpeg::error::RsmpegError;
use rsmpeg::{UnsafeDerefMut, ffi};

use crate::input::{Format, Input};
use crate::references::{References, packet_data};
use crate::{MovieError, MovieInfo, text};

/// What every frame of a movie shares (attached to each decoded frame).
#[derive(Clone, Debug)]
pub struct MovieMeta {
    pub info: MovieInfo,
    /// Frames in the stream (index length, or estimated).
    pub frame_count: usize,
    pub fps: Option<f64>,
    /// Long-GOP codec: frames depend on earlier ones, decode in runs ([`MovieDecoder::decode_run`]).
    pub long_gop: bool,
    /// Intra codec decoded in runs anyway, with frame threads: JPEG 2000 (a DCP frame is one
    /// tile, so slice threads do nothing, and one 2K frame takes ~0.85 s of CPU).
    pub intra_runs: bool,
    /// Long-GOP: frames where decoding can start (keyframes from the container index), sorted, at
    /// least [`SHORTEST_RUN`] apart.
    /// Empty if the container has none (then runs are fixed-size chunks).
    pub keyframes: Vec<usize>,
    /// Presentation timestamp of frame 0 (stream time base).
    pub start_pts: i64,
    /// Frame 0's time in seconds on the file's timeline (audio lines up with it by time).
    pub start_time: f64,
}

/// Open without FFmpeg's stream analysis, for a file whose streams are already known. `None`
/// when the result does not match what the first open found (then open fully).
fn open_quick(input: &Input, m: &MovieMeta) -> Result<Option<Format>, MovieError> {
    let input = crate::input::open(input, false)?;
    let Some(v) = &m.info.video else { return Ok(None) };
    let ok = input.streams().get(v.stream).is_some_and(|s| {
        // SAFETY: static name lookup.
        let codec = crate::text(unsafe { ffi::avcodec_get_name(s.codecpar().codec_id) });
        codec == v.codec && s.time_base.den > 0
    });
    Ok(ok.then_some(input))
}

/// Hardware decoding for [`MovieDecoder::open_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hw {
    /// Software only.
    Off,
    /// On the GPU where it can decode the stream (creating the D3D11 device first if needed).
    On,
    /// On the GPU if the D3D11 device is already there ([`crate::hw_warm_up`]); software
    /// otherwise, without waiting for it.
    IfReady,
}

/// Frames per run when a long-GOP movie has no keyframe index, and per run of an intra codec
/// decoded in runs. A run's frame threads leave ~one frame per thread decoded past its end, so
/// runs much longer than the thread count keep that waste small (8 threads: 1/7).
const FALLBACK_RUN: usize = 48;

/// More frames than this from one keyframe to the next: the index has gaps (FFmpeg lists only the
/// keyframes it came across, e.g. in an MPEG program stream), or the GOP is so long that one run of
/// it would keep every frame in it waiting for those before. Split into [`FALLBACK_RUN`]s.
const LONGEST_RUN: usize = 600;

/// Keyframes closer than this to the one before start no run of their own (FFV1 and all-intra H.264
/// have nothing but keyframes): one decoder with frame threads reading on is much faster than several
/// that seek for every frame (HD FFV1: runs of 1 played at 350 fps, runs of 12 at 1600).
const SHORTEST_RUN: usize = 12;

impl MovieMeta {
    /// The run of frames decoded together with frame `n`: from the keyframe at or before it to
    /// the frame before the next keyframe (long-GOP), `n` and the frames after it (intra in runs),
    /// or just `n` (intra).
    pub fn run_of(&self, n: usize) -> (usize, usize) {
        let last = self.frame_count.saturating_sub(1);
        if self.intra_runs {
            return (n, (n + FALLBACK_RUN - 1).min(last).max(n));
        }
        if !self.long_gop {
            return (n, n);
        }
        if self.keyframes.is_empty() {
            let a = n / FALLBACK_RUN * FALLBACK_RUN;
            return (a, (a + FALLBACK_RUN - 1).min(last).max(n));
        }
        let i = self.keyframes.partition_point(|&k| k <= n);
        let a = if i == 0 { 0 } else { self.keyframes[i - 1] };
        let b = self.keyframes.get(i).map_or(last, |&k| k - 1);
        if b.max(n) - a < LONGEST_RUN {
            return (a, b.max(n));
        }
        let a = a + (n - a) / FALLBACK_RUN * FALLBACK_RUN;
        (a, (a + FALLBACK_RUN - 1).min(b).max(n))
    }
}

pub struct MovieDecoder {
    input: Format,
    stream: usize,
    decoder: AVCodecContext,
    /// Timestamp (stream time base) of each frame, in presentation order.
    timestamps: Vec<i64>,
    /// Long-GOP: presentation timestamp of frame 0, and stream ticks per frame.
    start_pts: i64,
    ticks_per_frame: f64,
    /// Frame the demuxer reads next without seeking, if known.
    next: Option<usize>,
    meta: Arc<MovieMeta>,
    /// Was the latest frame decoded on the GPU? `None` before the first frame.
    on_gpu: Option<bool>,
    /// Set up to decode on the GPU (see [`Self::gpu`]).
    gpu: bool,
    /// Frames copied back from the GPU land here (reused).
    from_gpu: Option<AVFrame>,
    /// Which packets no other frame needs.
    references: References,
}

fn open_err(e: RsmpegError) -> MovieError {
    MovieError::Open(e.to_string())
}

fn decode_err(e: RsmpegError) -> MovieError {
    MovieError::Decode(e.to_string())
}

/// Does the MXF hold encrypted essence (SMPTE 429-6, DCPs with a KDM)? Its partition pack lists
/// the encrypted essence container label, within the first few hundred bytes. FFmpeg would hand
/// out the still encrypted frames.
fn mxf_encrypted(input: &Input) -> bool {
    const LABEL: [u8; 15] = [0x06, 0x0e, 0x2b, 0x34, 0x04, 0x01, 0x01, 0x07, 0x0d, 0x01, 0x03, 0x01, 0x02, 0x0b, 0x01];
    input.head(4096).is_ok_and(|h| h.windows(LABEL.len()).any(|w| w == LABEL))
}

impl MovieDecoder {
    /// Open `path` and get ready to decode. `meta` may be shared from an earlier open of the same
    /// file (it is probed otherwise). Software decoding. Blocks on I/O.
    pub fn open(input: impl Into<Input>, meta: Option<Arc<MovieMeta>>, threads: usize) -> Result<MovieDecoder, MovieError> {
        Self::open_with(input, meta, threads, Hw::Off)
    }

    /// [`Self::open`], with `hw`: whether to decode long-GOP codecs on the GPU (D3D11VA), frames
    /// copied back to memory. Streams the GPU cannot decode, and machines without a D3D11 video
    /// device, decode in software. [`Self::on_gpu`] tells which happened.
    pub fn open_with(input: impl Into<Input>, meta: Option<Arc<MovieMeta>>, threads: usize, hw: Hw) -> Result<MovieDecoder, MovieError> {
        let source: Input = input.into();
        // A reopen (meta known) skips FFmpeg's stream analysis, which decodes frames (~170 ms for
        // 4K H.264 in MP4) and is needed only once. If the quick open doesn't match, open fully.
        let mut input = match &meta {
            Some(m) => match open_quick(&source, m)? {
                Some(i) => i,
                None => crate::input::open(&source, true)?,
            },
            None => crate::input::open(&source, true)?,
        };
        let info = match &meta {
            Some(m) => m.info.clone(),
            None => crate::probe::from_context(&input)?,
        };
        if meta.is_none() && info.container.starts_with("MXF") && mxf_encrypted(&source) {
            return Err(MovieError::Unsupported("encrypted track file (a DCP that needs a KDM); Lantern does not decrypt".into()));
        }
        let v = info.video.clone().ok_or(MovieError::NoVideo)?;
        let stream = v.stream;
        // Only the video stream is demuxed (audio comes later, through its own reader).
        for (i, s) in input.streams_mut().iter_mut().enumerate() {
            if i != stream {
                // SAFETY: setting a plain field of an opened stream.
                unsafe { s.deref_mut().discard = ffi::AVDISCARD_ALL };
            }
        }
        // Reopens of a long-GOP movie have its keyframes in the meta.
        let at_start = meta.as_ref().is_some_and(|m| m.long_gop) || load_index(&mut input, stream);
        let st = &input.streams()[stream];
        // Intra-frame codecs decode frame n from its own packet; long-GOP codecs (H.264, H.265,
        // MPEG-2, ...) from the keyframe before it, in runs.
        // SAFETY: descriptor lookup returns a static entry or null.
        let desc = unsafe { ffi::avcodec_descriptor_get(st.codecpar().codec_id) };
        let intra = !desc.is_null() && unsafe { (*desc).props } as u32 & ffi::AV_CODEC_PROP_INTRA_ONLY != 0;
        let codec = AVCodec::find_decoder(st.codecpar().codec_id).ok_or_else(|| MovieError::Open(format!("no decoder for {}", v.codec)))?;
        let mut decoder = AVCodecContext::new(&codec);
        decoder.apply_codecpar(&st.codecpar()).map_err(open_err)?;
        decoder.set_pkt_timebase(st.time_base);
        // Intra: slice threads only (frame threads delay output by a frame per thread, and each
        // request wants one frame). Long-GOP: runs of frames, so frame threads pay off too. So
        // for JPEG 2000, decoded in runs (`MovieMeta::intra_runs`): 2K DCP, 4 loader threads,
        // 2 fps with slice threads, ~25 fps with 8 frame threads each.
        let intra_runs = intra && st.codecpar().codec_id == ffi::AV_CODEC_ID_JPEG2000;
        let thread_type = if intra && !intra_runs { ffi::FF_THREAD_SLICE } else { ffi::FF_THREAD_FRAME | ffi::FF_THREAD_SLICE };
        // SAFETY: plain fields, set before the decoder is opened.
        unsafe {
            decoder.deref_mut().thread_count = threads.max(1) as i32;
            decoder.deref_mut().thread_type = thread_type as i32;
        }
        // Intra codecs (ProRes, DNxHR, ...) have no GPU decoder. Without a device: software.
        let mut gpu = false;
        let use_gpu = match hw {
            Hw::Off => false,
            Hw::On => true,
            // Decided now, after the file was read: the device had that long to appear.
            Hw::IfReady => crate::hw::ready(),
        };
        if use_gpu && !intra {
            // SAFETY: setting fields of a codec context that is not opened yet.
            gpu = crate::hw::attach(unsafe { decoder.deref_mut() }).is_ok();
        }
        decoder.open(None).map_err(open_err)?;
        let references = References::of(&st.codecpar());

        let indexed = index_timestamps(st);
        // An index that lists only some of the frames (Matroska: one entry per cluster, say) does
        // not number them.
        let estimated = if intra { estimated_timestamps(st, &v) } else { Vec::new() };
        let timestamps = if indexed.len() < estimated.len() / 10 * 9 || indexed.is_empty() { estimated } else { indexed.clone() };
        let tb = st.time_base;
        let ticks_per_frame = match v.frame_rate {
            Some((num, den)) if tb.num > 0 && num > 0 => den as f64 * tb.den as f64 / (num as f64 * tb.num as f64),
            _ => 1.0,
        };
        // The first frame's presentation time is known after the stream analysis only: kept in
        // the shared meta for quick reopens.
        let clip = source.clip.unwrap_or_default();
        let start_pts = match &meta {
            Some(m) => m.start_pts,
            None if clip.start_pts.is_some() => clip.start_pts.unwrap_or(0),
            None if st.start_time != ffi::AV_NOPTS_VALUE => st.start_time,
            None => timestamps.first().copied().unwrap_or(0),
        };
        let meta = meta.unwrap_or_else(|| {
            // A clipped stream (a disc cell or play item) may go on past its end, and its index
            // knows only what the analysis saw: fixed-size runs.
            let keyframes = if intra || source.clip.is_some() { Vec::new() } else { keyframe_frames(st, indexed.first().copied().unwrap_or(0), ticks_per_frame) };
            let frame_count = match clip.frames {
                Some(n) => n,
                None if intra => timestamps.len(),
                None => v.frame_count.map_or(timestamps.len(), |n| n.max(0) as usize),
            };
            let start_time = start_pts as f64 * tb.num as f64 / tb.den.max(1) as f64;
            Arc::new(MovieMeta { frame_count, fps: v.fps(), long_gop: !intra, intra_runs, keyframes, start_pts, start_time, info })
        });
        Ok(MovieDecoder { input, stream, decoder, timestamps, start_pts, ticks_per_frame, next: at_start.then_some(0), meta, gpu, on_gpu: None, from_gpu: None, references })
    }

    /// Was the latest frame decoded on the GPU? `None` before the first frame.
    pub fn on_gpu(&self) -> Option<bool> {
        self.on_gpu
    }

    /// Set up for the GPU: asked for hardware decoding, long-GOP, and a D3D11 video device
    /// exists. Frames of a stream the GPU cannot decode still come from software ([`Self::on_gpu`]).
    pub fn gpu(&self) -> bool {
        self.gpu
    }

    pub fn meta(&self) -> &Arc<MovieMeta> {
        &self.meta
    }

    pub fn frame_count(&self) -> usize {
        self.meta.frame_count
    }

    /// The frame this decoder reads next without seeking, if known.
    pub fn next_frame(&self) -> Option<usize> {
        self.next
    }

    /// Decode frame `n` (0-based). `cancelled` is checked between packets. Long-GOP movies decode
    /// from the keyframe before `n`; use [`Self::decode_run`] to keep the frames on the way.
    pub fn decode(&mut self, n: usize, cancelled: &dyn Fn() -> bool) -> Result<RawImage, MovieError> {
        // Runs also for intra codecs with frame threads; and they number frames from the clip's
        // start (a DCP reel's entry point), the per-frame path below from the container's.
        if self.meta.long_gop || self.meta.intra_runs {
            let mut found = None;
            self.decode_run((n, n), cancelled, &mut |i, img| {
                if i == n {
                    found = Some(img);
                }
            })?;
            return found.ok_or(MovieError::NoFrame(n));
        }
        let target = *self.timestamps.get(n).ok_or(MovieError::NoFrame(n))?;
        if self.next != Some(n) {
            self.input.seek(self.stream as i32, target, ffi::AVSEEK_FLAG_BACKWARD as i32).map_err(decode_err)?;
            self.decoder.flush_buffers();
        }
        self.next = None;
        loop {
            if cancelled() {
                return Err(MovieError::Cancelled);
            }
            let Some(packet) = self.input.read_packet().map_err(decode_err)? else {
                return Err(MovieError::NoFrame(n));
            };
            if packet.stream_index as usize != self.stream {
                continue;
            }
            let ts = if packet.pts != ffi::AV_NOPTS_VALUE { packet.pts } else { packet.dts };
            if ts < target {
                continue; // intra: earlier frames need not be decoded
            }
            self.decoder.send_packet(Some(&packet)).map_err(decode_err)?;
            let frame = match self.decoder.receive_frame() {
                Ok(f) => f,
                // A decoder that holds frames back: drain it for this one.
                Err(RsmpegError::DecoderDrainError) => {
                    self.decoder.send_packet(None).map_err(decode_err)?;
                    let f = self.decoder.receive_frame().map_err(decode_err)?;
                    self.decoder.flush_buffers();
                    f
                }
                Err(e) => return Err(decode_err(e)),
            };
            if ts == target {
                self.next = Some(n + 1);
            }
            return self.frame_image(&frame, n);
        }
    }

    /// Long-GOP: decode frames `run.0..=run.1`, handing each to `deliver` as soon as it is decoded
    /// (frames just after the run may come along too: the decoder already had them). Starts from
    /// the keyframe before `run.0`, or reads on without seeking when this decoder stopped right
    /// before it. Frames are numbered by their presentation timestamp at the stream's frame rate.
    /// `cancelled` is checked between packets.
    pub fn decode_run(&mut self, run: (usize, usize), cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(usize, RawImage)) -> Result<(), MovieError> {
        let (a, b) = run;
        if a >= self.meta.frame_count {
            return Err(MovieError::NoFrame(a));
        }
        let mut delivered_a = false;
        // Seeking lands on the keyframe whose *decode* time is before the target; with reordered
        // frames its first shown frame can still be later. Then seek further back and retry.
        // Every frame of an intra codec is a keyframe: seek right to it. And never to before the
        // last known keyframe, or the whole GOP before it would be decoded too (half a frame on, as
        // timestamps are rounded).
        let mut back = if self.meta.long_gop { 4.0 } else { 0.0 };
        if let Some(&k) = self.meta.keyframes[..self.meta.keyframes.partition_point(|&k| k <= a)].last() {
            back = f64::min(back, (a - k) as f64 - 0.5);
        }
        let before = self.start_pts + ((a as f64 - 0.5) * self.ticks_per_frame) as i64;
        for _attempt in 0..4 {
            if self.next != Some(a) {
                let target = self.start_pts + ((a as f64 - back) * self.ticks_per_frame) as i64;
                let mut sought = self.input.seek(self.stream as i32, target, ffi::AVSEEK_FLAG_BACKWARD as i32);
                if sought.is_err() && target < self.start_pts {
                    // AVI has nothing before its first frame and refuses.
                    sought = self.input.seek(self.stream as i32, self.start_pts, ffi::AVSEEK_FLAG_BACKWARD as i32);
                }
                sought.map_err(decode_err)?;
                self.decoder.flush_buffers();
            }
            self.next = None;
            match self.run_from_here((a, b), before, cancelled, deliver, &mut delivered_a)? {
                RunEnd::Done(next) => {
                    self.next = next;
                    return Ok(());
                }
                RunEnd::StartedTooLate => back = back * 4.0 + 8.0,
            }
        }
        Err(MovieError::NoFrame(a))
    }

    /// Read and decode from the current position until frame `run.1` is delivered (or the stream
    /// ends). Frames shown before `before` are only decoded as far as others need them.
    fn run_from_here(&mut self, (a, b): (usize, usize), before: i64, cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(usize, RawImage), delivered_a: &mut bool) -> Result<RunEnd, MovieError> {
        let mut first_seen: Option<usize> = None;
        let mut last: Option<usize> = None;
        let mut eof = false;
        loop {
            if cancelled() {
                return Err(MovieError::Cancelled);
            }
            if !eof {
                match self.input.read_packet().map_err(decode_err)? {
                    Some(p) if p.stream_index as usize == self.stream && p.pts != ffi::AV_NOPTS_VALUE && p.pts < before && self.references.unused(packet_data(&p)) => continue,
                    Some(p) if p.stream_index as usize == self.stream => match self.decoder.send_packet(Some(&p)) {
                        Ok(()) | Err(RsmpegError::DecoderFullError) => {}
                        // A damaged packet: skip it, the decoder recovers at the next keyframe.
                        Err(_) => continue,
                    },
                    Some(_) => continue,
                    None => {
                        eof = true;
                        let _ = self.decoder.send_packet(None);
                    }
                }
            }
            loop {
                let frame = match self.decoder.receive_frame() {
                    Ok(f) => f,
                    Err(RsmpegError::DecoderDrainError) => break,
                    Err(RsmpegError::DecoderFlushedError) => {
                        // End of stream: everything decoded.
                        return Ok(match first_seen {
                            Some(f) if f > a && !*delivered_a => RunEnd::StartedTooLate,
                            // Landed after the last keyframe (an MPEG program stream near its end).
                            None => RunEnd::StartedTooLate,
                            _ => RunEnd::Done(None),
                        });
                    }
                    Err(e) => return Err(decode_err(e)),
                };
                let ts = if frame.best_effort_timestamp != ffi::AV_NOPTS_VALUE { frame.best_effort_timestamp } else { frame.pts };
                if ts == ffi::AV_NOPTS_VALUE {
                    continue;
                }
                let idx = ((ts - self.start_pts) as f64 / self.ticks_per_frame).round();
                if idx < 0.0 {
                    continue;
                }
                let idx = idx as usize;
                if first_seen.is_none() {
                    first_seen = Some(idx);
                    if idx > a && !*delivered_a {
                        return Ok(RunEnd::StartedTooLate);
                    }
                }
                let corrupt = frame.flags as u32 & ffi::AV_FRAME_FLAG_CORRUPT != 0;
                // Frames before the run's start (e.g. open-GOP leading frames) are skipped.
                if idx >= a && !corrupt && last.is_none_or(|l| idx > l) {
                    deliver(idx, self.frame_image(&frame, idx)?);
                    *delivered_a |= idx == a;
                    last = Some(idx);
                }
                if idx >= b {
                    // The decoder holds the next frames already; reading on continues seamlessly.
                    return Ok(RunEnd::Done(Some(idx + 1)));
                }
            }
            if eof {
                // Drained without reaching `b`: the stream ends earlier than its header said.
                return Ok(RunEnd::Done(None));
            }
        }
    }

    fn frame_image(&mut self, f: &AVFrame, n: usize) -> Result<RawImage, MovieError> {
        let gpu = crate::hw::is_hw(f);
        self.on_gpu = Some(gpu);
        let sw = if gpu { Some(crate::hw::download(f, &mut self.from_gpu)?) } else { None };
        let (layout, pixels) = copy_planes(sw.map_or(f, |s| s))?;
        let m = &self.meta;
        let timecode = match (m.info.timecode, m.fps) {
            (Some(tc), Some(fps)) => Some(tc.offset(n as i64, fps)),
            _ => None,
        };
        let pixel_aspect = m.info.video.as_ref().map_or(1.0, |v| v.pixel_aspect);
        // X'Y'Z' is shown as linear light (see `PlanarColor::Xyz`): the view curve applies.
        let xyz = matches!(layout.planes, lantern_core::Planes::Planar(Planar { color: PlanarColor::Xyz, .. }));
        let transfer = if xyz { Transfer::Linear } else { Transfer::Video };
        let info = ImageInfo { layout, timecode, frame_rate: m.fps, pixel_aspect, transfer, metadata: m.info.metadata.clone() };
        Ok(RawImage::decoded(info, pixels))
    }
}

/// Matroska keeps its index (the cues) at the end of the file, and FFmpeg reads it only on the first
/// seek: until then it knows the keyframe at the start alone. Seek, to the start. Returns whether the
/// file is (still) read from its start.
fn load_index(input: &mut Format, stream: usize) -> bool {
    // SAFETY: the format of an opened input, its name a static string.
    let matroska = unsafe { input.iformat.as_ref() }.is_some_and(|f| crate::text(f.name).starts_with("matroska"));
    if !matroska {
        return true;
    }
    let st = &input.streams()[stream];
    let start = if st.start_time != ffi::AV_NOPTS_VALUE { st.start_time } else { 0 };
    input.seek(stream as i32, start, ffi::AVSEEK_FLAG_BACKWARD as i32).is_ok()
}

/// Timestamps of the stream's index entries in presentation order (MOV, MXF; empty if none).
fn index_timestamps(st: &ffi::AVStream) -> Vec<i64> {
    let ptr = st as *const ffi::AVStream as *mut ffi::AVStream;
    // SAFETY: reading the index of an opened stream; entries are copied out at once.
    let count = unsafe { ffi::avformat_index_get_entries_count(ptr) }.max(0);
    let mut ts: Vec<i64> = (0..count)
        .filter_map(|i| {
            // SAFETY: `i` is in range; the entry is read before any other FFmpeg call.
            let e = unsafe { ffi::avformat_index_get_entry(ptr, i) };
            if e.is_null() {
                return None;
            }
            let e = unsafe { &*e };
            (e.flags() as u32 & ffi::AVINDEX_DISCARD_FRAME == 0).then_some(e.timestamp)
        })
        .collect();
    ts.sort_unstable();
    ts.dedup();
    ts
}

/// How a run ended.
enum RunEnd {
    /// Done; the frame the decoder reads next without seeking, if known.
    Done(Option<usize>),
    /// The first decoded frame was after the run's start, or there was none: seek further back.
    StartedTooLate,
}

/// Long-GOP: the frames where decoding can start, from the index's keyframe entries (decode
/// timestamps, converted to frame numbers from the first entry and the frame rate).
fn keyframe_frames(st: &ffi::AVStream, first_ts: i64, ticks_per_frame: f64) -> Vec<usize> {
    let ptr = st as *const ffi::AVStream as *mut ffi::AVStream;
    // SAFETY: reading the index of an opened stream; entries are copied out at once.
    let count = unsafe { ffi::avformat_index_get_entries_count(ptr) }.max(0);
    let mut out: Vec<usize> = (0..count)
        .filter_map(|i| {
            // SAFETY: `i` is in range; the entry is read before any other FFmpeg call.
            let e = unsafe { ffi::avformat_index_get_entry(ptr, i) };
            if e.is_null() {
                return None;
            }
            let e = unsafe { &*e };
            let key = e.flags() as u32 & ffi::AVINDEX_KEYFRAME != 0 && e.flags() as u32 & ffi::AVINDEX_DISCARD_FRAME == 0;
            key.then(|| ((e.timestamp - first_ts) as f64 / ticks_per_frame).round().max(0.0) as usize)
        })
        .collect();
    out.sort_unstable();
    let mut last = None;
    out.retain(|&k| {
        let keep = last.is_none_or(|l| k - l >= SHORTEST_RUN);
        if keep {
            last = Some(k);
        }
        keep
    });
    out
}

/// Without an index: one timestamp per frame from the start time and the frame rate.
fn estimated_timestamps(st: &ffi::AVStream, v: &crate::VideoInfo) -> Vec<i64> {
    let (Some((num, den)), Some(count)) = (v.frame_rate, v.frame_count) else { return Vec::new() };
    let tb = st.time_base;
    let start = if st.start_time != ffi::AV_NOPTS_VALUE { st.start_time } else { 0 };
    // ticks per frame = den / num seconds / (tb.num / tb.den)
    let per = den as f64 * tb.den as f64 / (num as f64 * tb.num as f64);
    (0..count.max(0)).map(|i| start + (i as f64 * per).round() as i64).collect()
}

/// The frame's planes copied into one buffer, with the layout that describes them.
fn copy_planes(f: &ffi::AVFrame) -> Result<(PixelLayout, Vec<u8>), MovieError> {
    let fmt = f.format as ffi::AVPixelFormat;
    // SAFETY: descriptor lookup for a pixel format the decoder produced.
    let desc = unsafe { ffi::av_pix_fmt_desc_get(fmt) };
    let name = || unsafe { text(ffi::av_get_pix_fmt_name(fmt)) };
    if desc.is_null() {
        return Err(MovieError::Decode(format!("unknown pixel format {fmt}")));
    }
    let d = unsafe { &*desc };
    match fmt {
        ffi::AV_PIX_FMT_XYZ12LE => return Ok(deinterleave_xyz12(f)),
        ffi::AV_PIX_FMT_UYVY422 | ffi::AV_PIX_FMT_YUYV422 => return Ok(deinterleave_422(f, fmt == ffi::AV_PIX_FMT_UYVY422)),
        _ => {}
    }
    let flags = d.flags;
    let unsupported = || MovieError::Unsupported(format!("pixel format {} not supported yet", name()));
    let nb = d.nb_components as usize;
    let depth = d.comp[0].depth as u8;
    // Planar formats (and single-component grey) are read as they are; anything else (packed
    // RGB, palettes, grey with alpha, 1-bit, big-endian) is converted.
    let flag = |x: u32| flags & x as u64 != 0;
    let direct = (flag(ffi::AV_PIX_FMT_FLAG_PLANAR) || nb == 1) && !flag(ffi::AV_PIX_FMT_FLAG_BE) && !flag(ffi::AV_PIX_FMT_FLAG_BITSTREAM) && !flag(ffi::AV_PIX_FMT_FLAG_PAL) && depth >= 8;
    if !direct || nb == 2 {
        return convert(f).ok_or_else(unsupported);
    }
    let (w, h) = (f.width.max(0) as u32, f.height.max(0) as u32);
    let wide = depth > 8;
    let rgb = flags & ffi::AV_PIX_FMT_FLAG_RGB as u64 != 0;
    let shift = (d.log2_chroma_w, d.log2_chroma_h);
    let interleaved = nb >= 3 && d.comp[1].plane == d.comp[2].plane;
    let channels = match nb {
        1 => ChannelLayout::Luma,
        3 => ChannelLayout::Rgb,
        4 => ChannelLayout::Rgba,
        _ => return Err(unsupported()),
    };
    // Planes in use and their heights.
    let planes = (0..nb).map(|c| d.comp[c].plane as usize).max().unwrap_or(0) + 1;
    let ch = h.div_ceil(1 << shift.1);
    let mut offsets = [0u32; 4];
    let mut strides = [0u32; 4];
    // One buffer of the final size (growing plane by plane copied the frame again), reused when
    // the cache has dropped a frame of this size: new memory is slow to fill on Windows.
    let total: usize = (0..planes).map(|p| f.linesize[p].max(0) as usize * if p == 1 || p == 2 { ch } else { h } as usize).sum();
    let mut pixels = lantern_core::buffers::take(total);
    for p in 0..planes {
        let ls = f.linesize[p];
        if ls <= 0 || f.data[p].is_null() {
            return Err(MovieError::Decode(format!("{}: plane {p} has no data", name())));
        }
        let rows = if p == 1 || p == 2 { ch } else { h };
        let bytes = ls as usize * rows as usize;
        offsets[p] = pixels.len() as u32;
        strides[p] = ls as u32;
        // SAFETY: the decoder's plane `p` holds `rows` lines of `linesize` bytes.
        pixels.extend_from_slice(unsafe { std::slice::from_raw_parts(f.data[p], bytes) });
    }
    // Our plane order: Y (or G or grey), Cb (B), Cr (R), alpha. FFmpeg's is the same for both
    // Y'CbCr and gbrp; NV12-style formats keep Cb/Cr together in plane 1.
    if interleaved {
        if planes > 2 {
            offsets[3] = offsets[2];
            strides[3] = strides[2];
        }
        offsets[2] = 0;
        strides[2] = 0;
    }
    let color = if rgb || nb == 1 {
        PlanarColor::Gbr
    } else {
        PlanarColor::Yuv(matrix(f.colorspace, h))
    };
    // Grey is full range unless tagged otherwise (as FFmpeg treats it).
    let grey_full = nb == 1 && f.color_range != ffi::AVCOL_RANGE_MPEG;
    let range = if f.color_range == ffi::AVCOL_RANGE_JPEG || name().starts_with("yuvj") || rgb || grey_full { Range::Full } else { Range::Limited };
    let planar = Planar { color, range, chroma_shift: (shift.0, shift.1), chroma_interleaved: interleaved, offsets, strides };
    let mut layout = PixelLayout::planar(w, h, channels, depth, planar);
    if wide && d.comp[0].shift > 0 {
        layout.packing = Packing::FilledA; // value in the high bits (P010)
    }
    if !layout.is_supported() {
        // E.g. 4:1:0 chroma: converted (the conversion's own formats are supported).
        let ours = fmt == ffi::AV_PIX_FMT_GBRP16LE || fmt == ffi::AV_PIX_FMT_GBRAP16LE;
        return if ours { Err(unsupported()) } else { convert(f).ok_or_else(unsupported) };
    }
    Ok((layout, pixels))
}

/// Any other pixel format converted by swscale to 16-bit planar RGB (with alpha if it has one).
/// Slower than reading planes as they are; for the rare formats (QuickTime Animation, PNG and
/// palette codecs, grey with alpha, 1-bit). `None` if swscale can't.
fn convert(f: &ffi::AVFrame) -> Option<(PixelLayout, Vec<u8>)> {
    let src = f.format as ffi::AVPixelFormat;
    // SAFETY: descriptor lookup for a pixel format the decoder produced.
    let desc = unsafe { ffi::av_pix_fmt_desc_get(src).as_ref()? };
    let alpha = desc.flags & ffi::AV_PIX_FMT_FLAG_ALPHA as u64 != 0;
    let dst_fmt = if alpha { ffi::AV_PIX_FMT_GBRAP16LE } else { ffi::AV_PIX_FMT_GBRP16LE };
    let (w, h) = (f.width, f.height);
    let flags = ffi::SWS_POINT | ffi::SWS_ACCURATE_RND | ffi::SWS_FULL_CHR_H_INT;
    let mut sws = rsmpeg::swscale::SwsContext::get_context(w, h, src, w, h, dst_fmt, flags, None, None, None)?;
    let mut dst = AVFrame::new();
    // SAFETY: plain fields of a frame without buffers, set before allocating them.
    unsafe {
        let d = dst.deref_mut();
        d.width = w;
        d.height = h;
        d.format = dst_fmt as i32;
        d.color_range = ffi::AVCOL_RANGE_JPEG;
    }
    dst.alloc_buffer().ok()?;
    // SAFETY: both frames have `h` lines of their formats; swscale reads `f` and writes `dst`.
    unsafe { sws.scale(f.data.as_ptr() as _, f.linesize.as_ptr(), 0, h, dst.data.as_ptr(), dst.linesize.as_ptr()) }.ok()?;
    copy_planes(&dst).ok()
}

/// Packed 8-bit 4:2:2 (`uyvy422`: Cb Y Cr Y, `yuyv422`: Y Cb Y Cr; uncompressed "2vuy" / "yuv2"
/// QuickTime) as tight Y, Cb, Cr planes.
fn deinterleave_422(f: &ffi::AVFrame, uyvy: bool) -> (PixelLayout, Vec<u8>) {
    let (w, h) = (f.width.max(0) as usize, f.height.max(0) as usize);
    let cw = w.div_ceil(2);
    let mut out = lantern_core::buffers::take(w * h + 2 * cw * h);
    out.resize(w * h + 2 * cw * h, 0);
    let ls = f.linesize[0].max(0) as usize;
    let (ys, rest) = out.split_at_mut(w * h);
    let (cbs, crs) = rest.split_at_mut(cw * h);
    let (y0, cb, y1, cr) = if uyvy { (1, 0, 3, 2) } else { (0, 1, 2, 3) };
    for row in 0..h {
        // SAFETY: plane 0 holds `h` lines of `linesize` bytes, 4 bytes per pair of pixels.
        let line = unsafe { std::slice::from_raw_parts(f.data[0].add(row * ls), cw * 4) };
        let (yr, br, rr) = (&mut ys[row * w..(row + 1) * w], &mut cbs[row * cw..(row + 1) * cw], &mut crs[row * cw..(row + 1) * cw]);
        for (i, q) in line.as_chunks::<4>().0.iter().enumerate() {
            yr[2 * i] = q[y0];
            if 2 * i + 1 < w {
                yr[2 * i + 1] = q[y1];
            }
            br[i] = q[cb];
            rr[i] = q[cr];
        }
    }
    let range = if f.color_range == ffi::AVCOL_RANGE_JPEG { Range::Full } else { Range::Limited };
    let layout = PixelLayout::planar_tight(w as u32, h as u32, ChannelLayout::Rgb, 8, PlanarColor::Yuv(matrix(f.colorspace, h as u32)), range, (1, 0));
    (layout, out)
}

/// `xyz12le` (JPEG 2000 digital cinema: X, Y, Z interleaved, 12 bits in the high bits of 16) as
/// three tight 12-bit planes (value in the low bits), so the planar unpack path converts it.
fn deinterleave_xyz12(f: &ffi::AVFrame) -> (PixelLayout, Vec<u8>) {
    let (w, h) = (f.width.max(0) as usize, f.height.max(0) as usize);
    let plane = w * h;
    let mut out = lantern_core::buffers::take(plane * 6);
    out.resize(plane * 6, 0);
    let ls = f.linesize[0].max(0) as usize;
    let (xs, rest) = out.split_at_mut(plane * 2);
    let (ys, zs) = rest.split_at_mut(plane * 2);
    for row in 0..h {
        // SAFETY: plane 0 holds `h` lines of `linesize` bytes, each with `w` 6-byte pixels.
        let line = unsafe { std::slice::from_raw_parts(f.data[0].add(row * ls), w * 6) };
        let at = row * w * 2;
        let (xr, yr, zr) = (&mut xs[at..at + w * 2], &mut ys[at..at + w * 2], &mut zs[at..at + w * 2]);
        for (i, px) in line.as_chunks::<6>().0.iter().enumerate() {
            let s = |k: usize| (u16::from_le_bytes([px[k], px[k + 1]]) >> 4).to_le_bytes();
            xr[i * 2..i * 2 + 2].copy_from_slice(&s(0));
            yr[i * 2..i * 2 + 2].copy_from_slice(&s(2));
            zr[i * 2..i * 2 + 2].copy_from_slice(&s(4));
        }
    }
    let layout = PixelLayout::planar_tight(w as u32, h as u32, ChannelLayout::Rgb, 12, PlanarColor::Xyz, Range::Full, (0, 0));
    (layout, out)
}

/// The Y'CbCr matrix: as tagged, else BT.709 for HD and up, BT.601 for SD.
fn matrix(space: ffi::AVColorSpace, height: u32) -> YuvMatrix {
    match space {
        ffi::AVCOL_SPC_BT709 => YuvMatrix::Bt709,
        ffi::AVCOL_SPC_BT470BG | ffi::AVCOL_SPC_SMPTE170M => YuvMatrix::Bt601,
        ffi::AVCOL_SPC_BT2020_NCL => YuvMatrix::Bt2020,
        _ if height >= 720 => YuvMatrix::Bt709,
        _ => YuvMatrix::Bt601,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_never_spans_a_hole_in_the_index() {
        let mut m = MovieMeta {
            info: MovieInfo::default(),
            frame_count: 100_000,
            fps: Some(24.0),
            long_gop: true,
            intra_runs: false,
            keyframes: vec![0, 240, 480, 50_000],
            start_pts: 0,
            start_time: 0.0,
        };
        assert_eq!((m.run_of(0), m.run_of(479)), ((0, 239), (240, 479)), "whole GOPs");
        // Keyframes known up to 480 only, then one far on: short runs, counted from the last known.
        assert_eq!((m.run_of(481), m.run_of(530)), ((480, 527), (528, 575)));
        assert_eq!(m.run_of(49_999).1, 49_999, "ends before the next keyframe");
        assert_eq!(m.run_of(99_999).1, 99_999);
        // Only the start is known (an MKV before its cues are read).
        m.keyframes = vec![0];
        let (a, b) = m.run_of(60_000);
        assert!(a <= 60_000 && 60_000 <= b && b - a < 48, "{a}..{b}");
    }

    #[test]
    fn xyz12_is_split_into_low_bit_planes() {
        let (w, h) = (3usize, 2usize);
        let mut f = AVFrame::new();
        // SAFETY: plain fields of a frame without buffers, set before allocating them.
        unsafe {
            let d = f.deref_mut();
            d.width = w as i32;
            d.height = h as i32;
            d.format = ffi::AV_PIX_FMT_XYZ12LE;
        }
        f.alloc_buffer().unwrap();
        let ls = f.linesize[0] as usize;
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    let code = ((y * w + x) * 3 + c) as u16 * 100;
                    // SAFETY: inside the frame's plane 0 (h lines of linesize bytes).
                    unsafe { std::ptr::copy_nonoverlapping((code << 4).to_le_bytes().as_ptr(), f.data[0].add(y * ls + x * 6 + c * 2), 2) };
                }
            }
        }
        let (l, px) = copy_planes(&f).unwrap();
        assert!(l.is_supported());
        assert!(matches!(l.planes, lantern_core::Planes::Planar(Planar { color: PlanarColor::Xyz, .. })));
        for y in 0..h as u32 {
            for x in 0..w as u32 {
                for c in 0..3 {
                    assert_eq!(l.sample(&px, x, y, c), ((y as usize * w + x as usize) * 3 + c as usize) as u32 * 100);
                }
            }
        }
    }
}
