//! The render thread on WASAPI: shared mode, event driven, 32-bit float at the device's own rate
//! and channel count (so Windows' mixer does no conversion).

use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::{Clock, Mode, PREFILL, Shared, take_frames};

/// Device buffer: 100 ms. Event driven, so it is topped up every engine period (~10 ms); the rest
/// is slack for a busy machine.
const BUFFER_100NS: i64 = 1_000_000;

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our own event handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs the successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

fn hr(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("audio output: {what}: {}", e.message())
}

pub(crate) fn run(shared: &Shared) -> Result<(), String> {
    // SAFETY: COM calls on this thread only; every pointer passed lives across the call.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(hr("COM"))?;
        let _com = Com;
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(hr("device list"))?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole).map_err(hr("no output device"))?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(hr("device"))?;

        let mix = client.GetMixFormat().map_err(hr("device format"))?;
        let (rate, channels) = ((*mix).nSamplesPerSec, (*mix).nChannels);
        let mask = if (*mix).wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE { (*(mix as *const WAVEFORMATEXTENSIBLE)).dwChannelMask } else { 0 };
        CoTaskMemFree(Some(mix as *const _));
        let block = 4 * channels;
        let format = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * block as u32,
                nBlockAlign: block,
                wBitsPerSample: 32,
                cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
            dwChannelMask: mask,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_100NS, 0, &format.Format, None)
            .map_err(hr("opening the device"))?;
        let event = Event(CreateEventW(None, false, false, None).map_err(hr("event"))?);
        client.SetEventHandle(event.0).map_err(hr("event"))?;
        let render: IAudioRenderClient = client.GetService().map_err(hr("render client"))?;
        let size = client.GetBufferSize().map_err(hr("buffer"))? as usize;
        // Between the device buffer and the speaker (the engine's own period and more).
        let latency = client.GetStreamLatency().unwrap_or(0) as f64 / 1e7;

        *shared.format.lock() = Some((rate, channels));
        shared.format_ready.notify_all();

        let ch = channels as usize;
        let prefill = (PREFILL * rate as f64) as usize * ch;
        let mut started = false;
        // Sample frames handed to the device since the current start, and that start's time.
        let mut written: u64 = 0;
        let mut base = 0.0;
        let mut generation = 0;
        let mut frames = Vec::new();
        while !shared.quit.load(std::sync::atomic::Ordering::Relaxed) {
            // Woken every device period while running; every 10 ms otherwise, to see commands.
            WaitForSingleObject(event.0, 10);
            let mut c = shared.control.lock();
            match c.mode {
                Mode::Stopped => {
                    if started {
                        let _ = client.Stop();
                        let _ = client.Reset();
                        started = false;
                    }
                    continue;
                }
                Mode::Starting => {
                    if started || generation != c.generation {
                        // Old sound must not play on: drop what the device still holds.
                        let _ = client.Stop();
                        let _ = client.Reset();
                        started = false;
                        generation = c.generation;
                    }
                    let ready = c.queue_generation == c.generation && (c.queue.len() >= prefill || c.ended);
                    if !ready {
                        continue;
                    }
                    base = c.at;
                    written = 0;
                    c.mode = Mode::Running;
                }
                Mode::Paused => {
                    if started {
                        let _ = client.Stop();
                        started = false;
                    }
                    drop(c);
                    if let Some(k) = shared.clock.lock().as_mut() {
                        k.running = false;
                    }
                    continue;
                }
                Mode::Running => {}
            }
            // Running: top up the device buffer from the queue.
            let padding = client.GetCurrentPadding().unwrap_or(size as u32) as usize;
            let room = size.saturating_sub(padding);
            let (n, starved) = take_frames(&mut c, room, ch, &mut frames);
            // A span played out (queue empty, device empty): stop by itself.
            let span_done = c.span.is_some() && c.ended && c.queue.is_empty() && n == 0 && padding == 0;
            if span_done {
                c.mode = Mode::Stopped;
            }
            drop(c);
            if span_done {
                *shared.clock.lock() = None;
                continue;
            }
            if n > 0 {
                let gain = shared.gain();
                if let Ok(p) = render.GetBuffer(n as u32) {
                    let dst = std::slice::from_raw_parts_mut(p as *mut f32, n * ch);
                    for (d, s) in dst.iter_mut().zip(&frames) {
                        *d = s * gain;
                    }
                    let _ = render.ReleaseBuffer(n as u32, 0);
                    written += n as u64;
                }
            }
            if !started && written > 0 {
                let _ = client.Start();
                started = true;
            }
            let queued = client.GetCurrentPadding().unwrap_or(0) as u64;
            let heard = (written.saturating_sub(queued)) as f64 / rate as f64 - latency;
            *shared.clock.lock() = Some(Clock { pos: base + heard.max(0.0), at: Instant::now(), running: !starved || queued > 0 });
        }
        let _ = client.Stop();
        Ok(())
    }
}
