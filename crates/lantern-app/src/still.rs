//! Stills: the frame on screen (or the marquee) as a PNG in `Pictures\Lantern` and on the
//! clipboard.
//!
//! The picture is rendered on the CPU at the frame's own resolution with the display shader's
//! math (`lantern_render::compare::shown_rgb`: mono to grey, exposure, LUT or view transform,
//! channel view, clamp), deinterlaced as on screen (`Deinterlace::taps`), so it is what the
//! viewer shows, without zoom, overlays or pixel aspect.
//! All of it runs on a worker thread; the UI only picks up the result.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use lantern_core::RawImage;
use lantern_lut::Lut;
use lantern_render::{Channel, Deinterlace, Display, compare::shown_rgb};

use crate::marquee::PxRect;

/// One still to take: the frame and how it is shown.
pub struct StillJob {
    pub image: Arc<RawImage>,
    pub lut: Option<Arc<Lut>>,
    /// 2^exposure.
    pub gain: f32,
    pub display: Display,
    pub channel: Channel,
    pub deinterlace: Deinterlace,
    /// Only this part (the marquee); `None`: the whole frame.
    pub area: Option<PxRect>,
    /// File name without extension, e.g. `A001_C002_0086400`.
    pub name: String,
}

/// What came of a still: the file written (and whether the clipboard took it), or an error.
pub type StillResult = Result<(PathBuf, bool), String>;

pub struct Stills {
    tx: Sender<StillResult>,
    rx: Receiver<StillResult>,
    busy: usize,
    /// The last result, for a short note in the viewer.
    pub note: Option<(StillResult, Instant)>,
}

impl Default for Stills {
    fn default() -> Self {
        let (tx, rx) = channel();
        Stills { tx, rx, busy: 0, note: None }
    }
}

impl Stills {
    pub fn take(&mut self, job: StillJob, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        self.busy += 1;
        std::thread::Builder::new()
            .name("still".into())
            .spawn(move || {
                let _ = tx.send(run(job));
                ctx.request_repaint();
            })
            .expect("spawn still thread");
    }

    pub fn is_busy(&self) -> bool {
        self.busy > 0
    }

    /// Finished stills since the last call (errors also go to the warnings).
    pub fn poll(&mut self, ctx: &egui::Context) -> Vec<String> {
        let mut warnings = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            self.busy -= 1;
            if let Err(e) = &r {
                warnings.push(format!("Still: {e}"));
            }
            self.note = Some((r, Instant::now()));
            ctx.request_repaint_after(NOTE_TIME);
        }
        warnings
    }

}

/// How long the note on the last still shows (a toast in the viewer).
pub const NOTE_TIME: Duration = Duration::from_secs(4);

fn run(job: StillJob) -> StillResult {
    let info = &job.image.info;
    let (iw, ih) = (info.layout.width, info.layout.height);
    let area = job.area.and_then(|r| r.clamp_to(iw, ih)).unwrap_or(PxRect { x: 0, y: 0, w: iw, h: ih });
    let rgba = render(&job, area);
    let dir = folder().ok_or("no Pictures folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = free_name(&dir, &job.name);
    write_png(&path, area.w, area.h, &rgba).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let copied = copy_to_clipboard(area.w, area.h, rgba);
    Ok((path, copied))
}

/// The shown pixels of `area` as RGBA8 (alpha 255), rows split over the cores.
fn render(job: &StillJob, area: PxRect) -> Vec<u8> {
    let layout = &job.image.info.layout;
    let data = job.image.data();
    let mono = layout.channels.is_mono();
    let lut = job.lut.as_deref();
    let row_bytes = area.w as usize * 4;
    let mut out = vec![0u8; row_bytes * area.h as usize];
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);
    let rows_per = (area.h as usize).div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (i, chunk) in out.chunks_mut(rows_per * row_bytes).enumerate() {
            s.spawn(move || {
                for (r, row) in chunk.chunks_exact_mut(row_bytes).enumerate() {
                    let y = area.y + (i * rows_per + r) as u32;
                    let taps = job.deinterlace.taps(y, layout.height);
                    for (c, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let x = area.x + c as u32;
                        let v = if job.deinterlace.is_on() {
                            taps.iter().filter(|t| t.1 != 0.0).fold([0.0; 4], |mut acc, &(ty, w)| {
                                let s = layout.rgba(data, x, ty);
                                for k in 0..4 {
                                    acc[k] += w * s[k];
                                }
                                acc
                            })
                        } else {
                            layout.rgba(data, x, y)
                        };
                        let rgb = shown_rgb(v, mono, lut, job.gain, job.display, job.channel);
                        *px = [to8(rgb[0]), to8(rgb[1]), to8(rgb[2]), 255];
                    }
                }
            });
        }
    });
    out
}

fn to8(v: f32) -> u8 {
    (v * 255.0 + 0.5) as u8
}

/// `Pictures\Lantern` (the known folder, so a moved or OneDrive Pictures folder is used).
fn folder() -> Option<PathBuf> {
    pictures().map(|p| p.join("Lantern"))
}

#[cfg(windows)]
fn pictures() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Pictures, SHGetKnownFolderPath};
    let mut p = std::ptr::null_mut();
    // SAFETY: on success `p` is a NUL-terminated wide string we free with CoTaskMemFree (also on
    // failure, as documented).
    let known = unsafe {
        let ok = SHGetKnownFolderPath(&FOLDERID_Pictures, 0, std::ptr::null_mut(), &mut p) >= 0 && !p.is_null();
        let path = ok.then(|| {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, len)))
        });
        CoTaskMemFree(p as *const _);
        path
    };
    known.or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Pictures")))
}

#[cfg(not(windows))]
fn pictures() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Pictures"))
}

/// `<name>.png`, or `<name>_2.png`, `_3`, … when taken before (a still is never overwritten).
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let name = sanitize(name);
    std::iter::once(dir.join(format!("{name}.png")))
        .chain((2..).map(|n| dir.join(format!("{name}_{n}.png"))))
        .find(|p| !p.exists())
        .expect("endless names")
}

/// Characters Windows does not allow in file names become `_`.
fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    if s.trim().is_empty() { "still".into() } else { s }
}

fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgb).map_err(|e| e.to_string())?;
    wr.finish().map_err(|e| e.to_string())
}

fn copy_to_clipboard(w: u32, h: u32, rgba: Vec<u8>) -> bool {
    let img = arboard::ImageData { width: w as usize, height: h as usize, bytes: rgba.into() };
    match arboard::Clipboard::new().and_then(|mut c| c.set_image(img)) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("still: clipboard: {e}");
            false
        }
    }
}

/// The file name for a still of `frame`: a sequence frame's own name (it carries the number),
/// else the source's name and the frame number.
pub fn still_name(frame_path: &Path, is_sequence: bool, frame: i64) -> String {
    let stem = frame_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if is_sequence { stem } else { format!("{stem}_{frame:06}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(still_name(Path::new(r"D:\scan\reel1_0086400.dpx"), true, 86400), "reel1_0086400");
        assert_eq!(still_name(Path::new(r"D:\clip.mov"), false, 17), "clip_000017");
        assert_eq!(sanitize("a:b?c"), "a_b_c");
        assert_eq!(sanitize(" "), "still");
    }

    #[test]
    fn never_overwrites() {
        let dir = std::env::temp_dir().join(format!("lantern-still-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = free_name(&dir, "x");
        assert_eq!(first, dir.join("x.png"));
        std::fs::write(&first, b"").unwrap();
        assert_eq!(free_name(&dir, "x"), dir.join("x_2.png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn renders_the_area() {
        use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, Transfer};
        // 4 x 2 8-bit RGB, pixel (x, y) = (x * 60, y * 200, 0).
        let layout = PixelLayout::interleaved(4, 2, ChannelLayout::Rgb, 8, Packing::Packed, false, 12);
        let px: Vec<u8> = (0..2).flat_map(|y| (0..4).flat_map(move |x| [x as u8 * 60, y as u8 * 200, 0])).collect();
        let image = Arc::new(RawImage::decoded(ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::default(), metadata: Metadata::default() }, px));
        let job = StillJob { image, lut: None, gain: 1.0, display: Display::default(), channel: Channel::Rgb, deinterlace: Deinterlace::Off, area: None, name: String::new() };
        let all = render(&job, PxRect { x: 0, y: 0, w: 4, h: 2 });
        assert_eq!(&all[..8], &[0, 0, 0, 255, 60, 0, 0, 255]);
        let part = render(&job, PxRect { x: 2, y: 1, w: 2, h: 1 });
        assert_eq!(part, vec![120, 200, 0, 255, 180, 200, 0, 255]);
        let green = StillJob { channel: Channel::Green, ..job };
        assert_eq!(&render(&green, PxRect { x: 1, y: 1, w: 1, h: 1 })[..3], &[200, 200, 200]);
        // Top field kept: line 1 interpolated from line 0 (mirrored at the edge); blend: 1/4 of line 1 on line 0.
        let top = StillJob { deinterlace: Deinterlace::Top, ..green };
        assert_eq!(&render(&top, PxRect { x: 1, y: 1, w: 1, h: 1 })[..3], &[0, 0, 0]);
        let blend = StillJob { deinterlace: Deinterlace::Blend, ..top };
        assert_eq!(&render(&blend, PxRect { x: 1, y: 0, w: 1, h: 1 })[..3], &[100, 100, 100]);
    }
}
