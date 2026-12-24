//! Decode an audio stream (of a movie, or a WAV / BWF file) to interleaved `f32` at the output
//! device's rate and channel count, from any point in time.
//!
//! Times are seconds on the file's own timeline (a stream's presentation timestamps), so a movie's
//! audio lines up with its video by timestamp. [`AudioDecoder::seek`] is sample-accurate: the
//! decoder lands on the packet before the wanted time and the samples before it are dropped;
//! where the stream has not started yet, silence fills in.
//!
//! One decoder per playback, on the thread that feeds the audio output (FFmpeg's resampler
//! context must stay on one thread).

use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avutil::{AVChannelLayout, AVFrame};
use rsmpeg::error::RsmpegError;
use rsmpeg::swresample::SwrContext;
use rsmpeg::{UnsafeDerefMut, ffi};

use crate::{AudioInfo, MovieError};

pub struct AudioDecoder {
    input: crate::input::Format,
    stream: usize,
    decoder: AVCodecContext,
    /// Built from the first decoded frame (and again if the input format changes).
    resampler: Option<(SwrContext, (i32, i32, u64))>,
    rate: u32,
    channels: u16,
    /// Keep the stream's own rate and channels (no resampling or remixing): for measuring.
    native: bool,
    time_base: f64,
    info: AudioInfo,
    start: f64,
    duration: Option<f64>,
    time_reference: Option<f64>,
    /// After a seek: the time the next output sample must have (`None` once lined up).
    target: Option<f64>,
    eof: bool,
}

// SAFETY: every FFmpeg object here is owned by this value alone and only used through `&mut self`;
// the decoder is created on one thread and may move to another before use.
unsafe impl Send for AudioDecoder {}

fn err(e: RsmpegError) -> MovieError {
    MovieError::Decode(e.to_string())
}

impl AudioDecoder {
    /// Open audio stream number `which` of `path` (0 = the first audio stream), decoding to
    /// `rate` Hz and `channels` channels. Blocks on I/O.
    pub fn open(input: impl Into<crate::Input>, which: usize, rate: u32, channels: u16) -> Result<AudioDecoder, MovieError> {
        Self::open_with(input.into(), which, Some((rate, channels)))
    }

    /// Open audio stream `which` decoding at the stream's own rate and with its own channels, in
    /// the file's channel order (see [`AudioInfo::channel_names`]). Blocks on I/O.
    pub fn open_native(input: impl Into<crate::Input>, which: usize) -> Result<AudioDecoder, MovieError> {
        Self::open_with(input.into(), which, None)
    }

    /// The rate and channel count of the decoded samples.
    pub fn output(&self) -> (u32, u16) {
        (self.rate, self.channels)
    }

    fn open_with(input: crate::Input, which: usize, out: Option<(u32, u16)>) -> Result<AudioDecoder, MovieError> {
        let mut input = crate::input::open(&input, true)?;
        let movie = crate::probe::from_context(&input)?;
        let info = movie.audio.get(which).cloned().ok_or_else(|| MovieError::Unsupported("no audio stream".into()))?;
        let stream = info.stream;
        for (i, s) in input.streams_mut().iter_mut().enumerate() {
            if i != stream {
                // SAFETY: setting a plain field of an opened stream.
                unsafe { s.deref_mut().discard = ffi::AVDISCARD_ALL };
            }
        }
        let st = &input.streams()[stream];
        let codec = AVCodec::find_decoder(st.codecpar().codec_id).ok_or_else(|| MovieError::Open(format!("no decoder for {}", info.codec)))?;
        let mut decoder = AVCodecContext::new(&codec);
        decoder.apply_codecpar(&st.codecpar()).map_err(err)?;
        decoder.set_pkt_timebase(st.time_base);
        decoder.open(None).map_err(err)?;
        let time_base = st.time_base.num as f64 / st.time_base.den.max(1) as f64;
        let start = if st.start_time != ffi::AV_NOPTS_VALUE { st.start_time as f64 * time_base } else { 0.0 };
        // BWF: samples since midnight at the file's own rate (the WAV demuxer's bext tag).
        // SAFETY: a lookup in the opened file's tag dictionary; the value is copied at once.
        let tag = unsafe {
            let e = ffi::av_dict_get(input.metadata, c"time_reference".as_ptr(), std::ptr::null(), 0);
            if e.is_null() { String::new() } else { crate::text((*e).value) }
        };
        let time_reference = tag.trim().parse::<u64>().ok().filter(|_| info.sample_rate > 0).map(|s| s as f64 / info.sample_rate as f64);
        let native = out.is_none();
        let (rate, channels) = out.unwrap_or((info.sample_rate.max(1), info.channels.clamp(1, u16::MAX as u32) as u16));
        let duration = movie.duration;
        Ok(AudioDecoder { input, stream, decoder, resampler: None, rate, channels, native, time_base, info, start, duration, time_reference, target: Some(start), eof: false })
    }

    pub fn info(&self) -> &AudioInfo {
        &self.info
    }

    /// Time of the stream's first sample on the file's timeline, in seconds.
    pub fn start(&self) -> f64 {
        self.start
    }

    /// The file's duration in seconds, if the container knows it.
    pub fn duration(&self) -> Option<f64> {
        self.duration
    }

    /// BWF time reference: the first sample's time of day in seconds, if the file has one.
    pub fn time_reference(&self) -> Option<f64> {
        self.time_reference
    }

    /// Continue from time `t` (seconds, file timeline). Times before the stream starts give
    /// silence first.
    pub fn seek(&mut self, t: f64) -> Result<(), MovieError> {
        let ts = ((t.max(self.start) / self.time_base) as i64).max(0);
        self.input.seek(self.stream as i32, ts, ffi::AVSEEK_FLAG_BACKWARD as i32).map_err(err)?;
        self.decoder.flush_buffers();
        self.resampler = None;
        self.target = Some(t);
        self.eof = false;
        Ok(())
    }

    /// Append the next decoded samples (interleaved, `channels` per sample frame) to `out`.
    /// `false` once the stream has ended (nothing appended).
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, MovieError> {
        loop {
            match self.decoder.receive_frame() {
                Ok(frame) => {
                    if self.convert(&frame, out)? {
                        return Ok(true);
                    }
                }
                Err(RsmpegError::DecoderDrainError) => {}
                Err(RsmpegError::DecoderFlushedError) => return Ok(false),
                Err(e) => return Err(err(e)),
            }
            if self.eof {
                return Ok(false);
            }
            match self.input.read_packet().map_err(err)? {
                Some(p) if p.stream_index as usize == self.stream => {
                    // A damaged packet is skipped; the next one decodes again.
                    let _ = self.decoder.send_packet(Some(&p));
                }
                Some(_) => {}
                None => {
                    self.eof = true;
                    let _ = self.decoder.send_packet(None);
                }
            }
        }
    }

    /// Resample `frame` into `out`, lining up with the seek target first. `false` if every
    /// sample was before the target.
    fn convert(&mut self, frame: &AVFrame, out: &mut Vec<f32>) -> Result<bool, MovieError> {
        let n = frame.nb_samples;
        if n <= 0 {
            return Ok(false);
        }
        let key = (frame.format, frame.sample_rate, frame.ch_layout.nb_channels as u64 | (unsafe { frame.ch_layout.u.mask } << 8));
        if self.resampler.as_ref().is_none_or(|(_, k)| *k != key) {
            let mut out_layout = AVChannelLayout::from_nb_channels(self.channels as i32);
            if self.native && frame.ch_layout.nb_channels == self.channels as i32 {
                // Same channels in the same order: only the sample format changes.
                // SAFETY: copies a valid layout into one this code owns.
                unsafe { ffi::av_channel_layout_copy(out_layout.as_mut_ptr(), &frame.ch_layout) };
            }
            let mut s = SwrContext::new(&out_layout, ffi::AV_SAMPLE_FMT_FLT, self.rate as i32, &frame.ch_layout, frame.format, frame.sample_rate).map_err(err)?;
            s.init().map_err(err)?;
            self.resampler = Some((s, key));
        }
        let (swr, _) = self.resampler.as_mut().expect("set above");
        let ch = self.channels as usize;
        let room = swr.get_out_samples(n).max(0) as usize + 32;
        let at = out.len();
        out.resize(at + room * ch, 0.0);
        let mut dst = out[at..].as_mut_ptr() as *mut u8;
        // SAFETY: `dst` has room for `room` interleaved sample frames; the input planes are the
        // frame's own (`extended_data`, `nb_samples` long).
        let got = unsafe { swr.convert(&mut dst, room as i32, frame.extended_data as *const *const u8, n) }.map_err(err)? as usize;
        out.truncate(at + got * ch);

        if let Some(target) = self.target.take() {
            let pts = if frame.best_effort_timestamp != ffi::AV_NOPTS_VALUE { frame.best_effort_timestamp } else { frame.pts };
            let t = if pts != ffi::AV_NOPTS_VALUE { pts as f64 * self.time_base } else { target };
            let offset = ((target - t) * self.rate as f64).round() as i64;
            if offset > 0 {
                // Samples before the target: drop them (the rest of this frame stays).
                let drop = (offset as usize).min(got);
                out.drain(at..at + drop * ch);
                if drop == got {
                    // Still before the target: line up again on the next frame.
                    self.target = Some(target);
                    return Ok(false);
                }
            } else if offset < 0 {
                // The stream starts after the target: silence until it does.
                let gap = (-offset) as usize * ch;
                out.splice(at..at, std::iter::repeat_n(0.0, gap));
            }
        }
        Ok(out.len() > at)
    }
}
