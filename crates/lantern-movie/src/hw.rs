//! Hardware decoding through D3D11VA (any GPU with a Windows video decoder).
//!
//! One D3D11 device for the whole process, shared by every decoder (FFmpeg makes it
//! multithread-protected and locks around its own use). A decoder asks for D3D11 surfaces in its
//! `get_format` callback; when the GPU cannot decode the stream (codec, profile, size), FFmpeg
//! offers no D3D11 format or its hwaccel set-up fails, and the decoder carries on in software by
//! itself. Decoded frames are copied back to memory (NV12 / P010) and go down the usual planar
//! YUV path ([`download`]).

use std::sync::OnceLock;

use rsmpeg::avutil::AVFrame;
use rsmpeg::ffi;

use crate::MovieError;

/// The process-wide D3D11VA device (an `AVBufferRef`), created on first use.
struct Device(*mut ffi::AVBufferRef);

// SAFETY: the reference itself is only read (and new references taken) after creation; FFmpeg
// protects the D3D11 device it wraps with its own lock.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

/// The D3D11 surface pixel format, looked up by name (the binding's constants came from other
/// headers, so names are safer than numbers).
fn d3d11_format() -> ffi::AVPixelFormat {
    static F: OnceLock<ffi::AVPixelFormat> = OnceLock::new();
    // SAFETY: name lookup.
    *F.get_or_init(|| unsafe { ffi::av_get_pix_fmt(c"d3d11".as_ptr()) })
}

static DEVICE: OnceLock<Result<Device, String>> = OnceLock::new();

/// Is the device created (or known to be missing)? Does not wait for a creation under way.
pub fn ready() -> bool {
    DEVICE.get().is_some()
}

fn device() -> Result<&'static Device, &'static str> {
    DEVICE
        .get_or_init(|| {
            // SAFETY: name lookup, then a standard device creation (null on failure).
            unsafe {
                let kind = ffi::av_hwdevice_find_type_by_name(c"d3d11va".as_ptr());
                if kind == ffi::AV_HWDEVICE_TYPE_NONE {
                    return Err("this FFmpeg has no D3D11VA".into());
                }
                let mut p = std::ptr::null_mut();
                let r = ffi::av_hwdevice_ctx_create(&mut p, kind, std::ptr::null(), std::ptr::null_mut(), 0);
                if r < 0 || p.is_null() {
                    return Err(format!("no D3D11 video device ({})", crate::error_text(r)));
                }
                Ok(Device(p))
            }
        })
        .as_ref()
        .map_err(String::as_str)
}

/// Why hardware decoding is not available on this machine, if it is not (creates the device).
pub fn unavailable() -> Option<&'static str> {
    device().err()
}

/// Create the device on a background thread, if not done yet. Creating it loads the graphics
/// driver's D3D11 part (~130 ms): started when a movie is opened, it overlaps FFmpeg reading the
/// file instead of delaying the first frame.
pub fn warm_up() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("lantern-d3d11".into()).spawn(|| {
            let _ = crate::ffmpeg().is_ok() && device().is_ok();
        });
    });
}

/// Ask `ctx` (not opened yet) for D3D11 surfaces. `Err` if there is no device.
pub(crate) fn attach(ctx: &mut ffi::AVCodecContext) -> Result<(), MovieError> {
    let dev = device().map_err(|e| MovieError::Decode(e.into()))?;
    if d3d11_format() == ffi::AV_PIX_FMT_NONE {
        return Err(MovieError::Decode("this FFmpeg has no D3D11 pixel format".into()));
    }
    // SAFETY: a new reference to the shared device, owned (and released) by the codec context.
    let r = unsafe { ffi::av_buffer_ref(dev.0) };
    if r.is_null() {
        return Err(MovieError::Decode("out of memory".into()));
    }
    ctx.hw_device_ctx = r;
    ctx.get_format = Some(pick_d3d11);
    Ok(())
}

/// `get_format`: D3D11 surfaces when offered, else FFmpeg's default (software) choice.
unsafe extern "C" fn pick_d3d11(ctx: *mut ffi::AVCodecContext, formats: *const ffi::AVPixelFormat) -> ffi::AVPixelFormat {
    let want = d3d11_format();
    let mut p = formats;
    // SAFETY: FFmpeg passes a list ended by AV_PIX_FMT_NONE.
    unsafe {
        while *p != ffi::AV_PIX_FMT_NONE {
            if *p == want {
                return want;
            }
            p = p.add(1);
        }
        ffi::avcodec_default_get_format(ctx, formats)
    }
}

/// Is `f` a GPU surface (to be downloaded before use)?
pub(crate) fn is_hw(f: &ffi::AVFrame) -> bool {
    f.format == d3d11_format() && f.format != ffi::AV_PIX_FMT_NONE
}


/// Copy a GPU surface back to memory (NV12, P010, ...) with the frame's colour properties, into
/// `buffer`: a frame kept by the decoder and reused while the size and format stay the same (a
/// new 4K buffer per frame cost more than the copy itself).
pub(crate) fn download<'a>(f: &AVFrame, buffer: &'a mut Option<AVFrame>) -> Result<&'a AVFrame, MovieError> {
    let err = |what: &str, r: i32| MovieError::Decode(format!("{what}: {}", crate::error_text(r)));
    // SAFETY: `f` is a decoded hardware frame, so it has a frames context.
    let format = unsafe { (*((*f.hw_frames_ctx).data as *const ffi::AVHWFramesContext)).sw_format };
    let fits = buffer.as_ref().is_some_and(|b| b.format == format && b.width == f.width && b.height == f.height);
    if !fits {
        let mut b = AVFrame::new();
        // SAFETY: a fresh frame: set its size and format, then allocate its planes.
        let r = unsafe {
            let p = b.as_mut_ptr();
            (*p).format = format;
            (*p).width = f.width;
            (*p).height = f.height;
            ffi::av_frame_get_buffer(p, 0)
        };
        if r < 0 {
            return Err(err("no memory for a frame from the GPU", r));
        }
        *buffer = Some(b);
    }
    let b = buffer.as_mut().expect("set above");
    // SAFETY: `b` holds the only reference to its planes (copied out before the next frame);
    // props copy metadata only.
    unsafe {
        let r = ffi::av_hwframe_transfer_data(b.as_mut_ptr(), f.as_ptr(), 0);
        if r < 0 {
            return Err(err("copy from the GPU failed", r));
        }
        ffi::av_frame_copy_props(b.as_mut_ptr(), f.as_ptr());
    }
    Ok(b)
}
