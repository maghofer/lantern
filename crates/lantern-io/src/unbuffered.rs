//! Unbuffered, overlapped file reads for local drives (Windows).
//!
//! Measured on the work machine (59 MB frames, cold): buffered `std::fs` reads managed
//! 3.7–5.1 GB/s with 4 threads and got *slower* with more threads (2.9 GB/s with 16), while
//! this path reached 10.8 GB/s (MP700 PRO SSD) and 15.3 GB/s (NVMe RAID), and a single frame took
//! 12 ms instead of 16–20 ms. It also keeps Windows from holding a second copy of every frame in
//! its file cache. On SMB shares it was no faster than buffered reads, so those stay buffered.
//!
//! `FILE_FLAG_NO_BUFFERING` needs sector-aligned memory, offsets and sizes. The file is read
//! into an ordinary `Vec<u8>` at the first 4 KB-aligned position, so no copy is needed
//! afterwards; [`FileBytes::start`](crate::FileBytes) records where the file begins.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING, GENERIC_READ, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileSizeEx, OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::{FileBytes, IoError};

/// Alignment for buffer, offsets and sizes (covers 512-byte and 4 KB sectors).
const SECTOR: usize = 4096;
/// Bytes per request, and requests in flight per file (4 x 4 MB was best in the measurements).
const CHUNK: usize = 4 << 20;
const DEPTH: usize = 4;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle we opened and own.
        unsafe { CloseHandle(self.0) };
    }
}

/// One request slot: its OVERLAPPED (boxed, so its address is stable while the request runs)
/// and event.
struct Slot(Box<OVERLAPPED>);

impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: the event was created for this slot; no request uses it any more.
        unsafe { CloseHandle(self.0.hEvent) };
    }
}

fn io_error(code: u32) -> IoError {
    IoError::Io(std::io::Error::from_raw_os_error(code as i32))
}

/// Read `path` unbuffered. `Ok(None)` means this drive does not support it (use buffered reads).
pub(crate) fn read(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Option<FileBytes>, IoError> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: NUL-terminated path; the handle is closed by `Handle`.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let e = std::io::Error::last_os_error();
        return match e.kind() {
            std::io::ErrorKind::NotFound => Err(IoError::NotFound),
            _ if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => Ok(None),
            _ => Err(IoError::Io(e)),
        };
    }
    let h = Handle(h);
    let mut size = 0i64;
    // SAFETY: valid handle and out-pointer.
    if unsafe { GetFileSizeEx(h.0, &mut size) } == 0 {
        return Err(IoError::Io(std::io::Error::last_os_error()));
    }
    let len = size as usize;
    let padded = len.next_multiple_of(SECTOR);

    // Room for the alignment gap, the sector-rounded read and a little GPU padding, so nothing
    // reallocates (and copies) later.
    // A reused frame buffer when one fits: new memory is slow to fill on Windows.
    let mut buf: Vec<u8> = lantern_core::buffers::take(SECTOR + padded + 8);
    let base = buf.as_mut_ptr();
    let start = base.align_offset(SECTOR);
    // SAFETY: `start < SECTOR <= capacity`; zeroing the gap makes `buf[..start]` initialized.
    unsafe { std::ptr::write_bytes(base, 0, start) };
    // SAFETY: in bounds (see capacity).
    let dst = unsafe { base.add(start) };

    let chunks = padded.div_ceil(CHUNK);
    let mut slots = Vec::with_capacity(DEPTH.min(chunks));
    for _ in 0..DEPTH.min(chunks) {
        // SAFETY: plain struct of integers and a handle; zero is its documented initial state.
        let mut o: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        // SAFETY: manual-reset, unnamed event.
        o.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if o.hEvent.is_null() {
            return Err(IoError::Io(std::io::Error::last_os_error()));
        }
        slots.push(Slot(o));
    }

    // Chunk c runs in slot c % DEPTH; chunks are awaited in order and each finished slot takes
    // the chunk DEPTH further on. Every issued request is awaited before `buf` or the slots go
    // away, also on errors and cancellation.
    let issue = |slot: &mut Slot, c: usize| -> Result<(), u32> {
        let off = c * CHUNK;
        let o = &mut *slot.0;
        o.Anonymous.Anonymous.Offset = off as u32;
        o.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
        let want = CHUNK.min(padded - off) as u32;
        // SAFETY: the target range lies inside `buf`'s capacity and stays valid until awaited.
        let ok = unsafe { ReadFile(h.0, dst.add(off), want, std::ptr::null_mut(), o) };
        let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
        if ok != 0 || err == ERROR_IO_PENDING { Ok(()) } else { Err(err) }
    };
    let wait = |slot: &Slot| -> Result<usize, u32> {
        let mut got = 0u32;
        // SAFETY: the request in this slot was issued on `h`.
        let ok = unsafe { GetOverlappedResult(h.0, &*slot.0, &mut got, 1) };
        let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
        if ok != 0 || err == ERROR_HANDLE_EOF { Ok(got as usize) } else { Err(err) }
    };

    let mut issued = 0;
    let mut failure: Option<Result<Option<FileBytes>, IoError>> = None;
    while issued < slots.len() {
        if let Err(e) = issue(&mut slots[issued], issued) {
            failure = Some(if e == ERROR_INVALID_PARAMETER { Ok(None) } else { Err(io_error(e)) });
            break;
        }
        issued += 1;
    }
    let mut total = 0usize;
    let mut c = 0;
    while c < issued {
        let slot = c % slots.len();
        match wait(&slots[slot]) {
            Ok(n) => total += n,
            Err(e) => {
                failure.get_or_insert(if e == ERROR_INVALID_PARAMETER { Ok(None) } else { Err(io_error(e)) });
            }
        }
        c += 1;
        if failure.is_none() && cancelled() {
            failure = Some(Err(IoError::Cancelled));
        }
        if failure.is_some() {
            // Stop what is still running, then wait for it before giving up the buffer.
            // SAFETY: cancels only this handle's requests.
            unsafe { CancelIoEx(h.0, std::ptr::null()) };
            while c < issued {
                let _ = wait(&slots[c % slots.len()]);
                c += 1;
            }
            break;
        }
        if issued < chunks {
            if let Err(e) = issue(&mut slots[slot], issued) {
                failure = Some(if e == ERROR_INVALID_PARAMETER { Ok(None) } else { Err(io_error(e)) });
                unsafe { CancelIoEx(h.0, std::ptr::null()) };
                while c < issued {
                    let _ = wait(&slots[c % slots.len()]);
                    c += 1;
                }
                break;
            }
            issued += 1;
        }
    }
    if let Some(f) = failure {
        // A cancelled or failed read hands its buffer on to the next one.
        lantern_core::buffers::give(buf);
        return f;
    }
    if total < len {
        lantern_core::buffers::give(buf);
        return Err(IoError::Truncated { need: len, have: total });
    }
    // SAFETY: `start..start + len` was written by the reads above (`total >= len`), and the
    // gap before it was zeroed.
    unsafe { buf.set_len(start + len) };
    Ok(Some(FileBytes { buf, start }))
}

/// Is `path` on a network drive (UNC path or mapped drive)?
pub fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match path.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                let root: Vec<u16> = format!("{}:\\", d as char).encode_utf16().chain([0]).collect();
                // SAFETY: NUL-terminated root path.
                unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
            }
            _ => false,
        },
        _ => false,
    }
}
