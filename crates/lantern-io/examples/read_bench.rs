//! Compare ways of reading whole frame files (Windows).
//!
//! cargo run --release -p lantern-io --example read_bench -- <folder> --mode MODE
//!     [--skip K] [--files N] [--threads T] [--chunk-mb C] [--qd D]
//!
//! Reads files K .. K+N-1 of the folder (sorted by name), T files at a time, and reports the
//! throughput and per-file read times.
//!
//! Modes:
//! - `buffered`: `std::fs::File`, C MB chunks (what Lantern does today)
//! - `unbuffered`: `FILE_FLAG_NO_BUFFERING`, one C MB request at a time into an aligned buffer
//! - `overlapped`: `FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED`, D requests of C MB in flight
//!   per file (with T = 1 this is "one frame split into D parallel range reads")
//!
//! Windows caches file data, so a repeat run on the same files measures RAM. Use other files, or
//! push them out of the cache first.

#[cfg(not(windows))]
fn main() {
    eprintln!("read_bench is Windows-only");
}

#[cfg(windows)]
fn main() {
    win::main();
}

#[cfg(windows)]
mod win {
    use std::alloc::{Layout, alloc, dealloc};
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    };
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;

    /// Sector-aligned buffer, as unbuffered I/O requires.
    struct Aligned {
        ptr: *mut u8,
        layout: Layout,
    }

    impl Aligned {
        fn new(len: usize) -> Aligned {
            let layout = Layout::from_size_align(len.next_multiple_of(4096).max(4096), 4096).unwrap();
            // SAFETY: non-zero size.
            let ptr = unsafe { alloc(layout) };
            assert!(!ptr.is_null());
            Aligned { ptr, layout }
        }
    }

    impl Drop for Aligned {
        fn drop(&mut self) {
            // SAFETY: allocated with this layout.
            unsafe { dealloc(self.ptr, self.layout) }
        }
    }

    fn open(path: &Path, flags: u32) -> HANDLE {
        let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: NUL-terminated path.
        let h = unsafe {
            CreateFileW(w.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, flags, std::ptr::null_mut())
        };
        assert!(h != INVALID_HANDLE_VALUE, "open {}: {}", path.display(), std::io::Error::last_os_error());
        h
    }

    fn read_buffered(path: &Path, chunk: u64) -> usize {
        let mut f = std::fs::File::open(path).unwrap();
        let len = f.metadata().unwrap().len() as usize;
        let mut v = Vec::with_capacity(len + 8);
        while (&mut f).take(chunk).read_to_end(&mut v).unwrap() > 0 {}
        v.len()
    }

    fn read_unbuffered(path: &Path, chunk: usize) -> usize {
        let len = std::fs::metadata(path).unwrap().len() as usize;
        let buf = Aligned::new(len);
        let h = open(path, FILE_FLAG_NO_BUFFERING);
        let mut off = 0;
        while off < len {
            let want = chunk.min(len.next_multiple_of(4096) - off) as u32;
            let mut got = 0u32;
            // SAFETY: the buffer covers off..off+want (rounded-up length).
            let ok = unsafe { ReadFile(h, buf.ptr.add(off), want, &mut got, std::ptr::null_mut()) };
            assert!(ok != 0 || unsafe { GetLastError() } == ERROR_HANDLE_EOF, "read failed");
            if got == 0 {
                break;
            }
            off += got as usize;
        }
        unsafe { CloseHandle(h) };
        off.min(len)
    }

    fn read_overlapped(path: &Path, chunk: usize, qd: usize) -> usize {
        let len = std::fs::metadata(path).unwrap().len() as usize;
        let buf = Aligned::new(len);
        let h = open(path, FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED);
        let padded = len.next_multiple_of(4096);
        let starts: Vec<usize> = (0..padded).step_by(chunk).collect();
        // SAFETY (whole block): each request reads into its own part of `buf`, and every
        // request is waited for before `buf` and the OVERLAPPEDs are dropped.
        let mut ovs: Vec<Box<OVERLAPPED>> = (0..qd.min(starts.len()))
            .map(|_| {
                let mut o: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
                o.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
                o
            })
            .collect();
        let issue = |o: &mut OVERLAPPED, start: usize| {
            o.Anonymous.Anonymous.Offset = start as u32;
            o.Anonymous.Anonymous.OffsetHigh = (start >> 32) as u32;
            let want = chunk.min(padded - start) as u32;
            let ok = unsafe { ReadFile(h, buf.ptr.add(start), want, std::ptr::null_mut(), o) };
            assert!(ok != 0 || unsafe { GetLastError() } == ERROR_IO_PENDING, "read failed");
        };
        let mut next = 0;
        let mut total = 0usize;
        for o in ovs.iter_mut() {
            issue(o, starts[next]);
            next += 1;
        }
        // Wait in order, reissue each slot with the next chunk.
        let mut slot = 0;
        let mut pending = ovs.len();
        while pending > 0 {
            let o = &mut ovs[slot];
            let mut got = 0u32;
            let ok = unsafe { GetOverlappedResult(h, &**o, &mut got, 1) };
            assert!(ok != 0 || unsafe { GetLastError() } == ERROR_HANDLE_EOF, "overlapped read failed");
            total += got as usize;
            if next < starts.len() {
                issue(o, starts[next]);
                next += 1;
            } else {
                pending -= 1;
            }
            slot = (slot + 1) % ovs.len();
        }
        for o in &ovs {
            unsafe { CloseHandle(o.hEvent) };
        }
        unsafe { CloseHandle(h) };
        total.min(len)
    }

    pub fn main() {
        let mut args = std::env::args().skip(1);
        let mut dir: Option<PathBuf> = None;
        let (mut mode, mut skip, mut files, mut threads, mut chunk_mb, mut qd) = ("buffered".to_string(), 0usize, 24usize, 4usize, 4usize, 4usize);
        while let Some(a) = args.next() {
            let mut v = || args.next().unwrap();
            match a.as_str() {
                "--mode" => mode = v(),
                "--skip" => skip = v().parse().unwrap(),
                "--files" => files = v().parse().unwrap(),
                "--threads" => threads = v().parse().unwrap(),
                "--chunk-mb" => chunk_mb = v().parse().unwrap(),
                "--qd" => qd = v().parse().unwrap(),
                _ => dir = Some(a.into()),
            }
        }
        let dir = dir.expect("usage: read_bench <folder> --mode buffered|unbuffered|overlapped");
        let mut all: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect();
        all.sort();
        let list: Vec<PathBuf> = all.into_iter().skip(skip).take(files).collect();
        let chunk = chunk_mb << 20;

        let next = AtomicUsize::new(0);
        let bytes = AtomicU64::new(0);
        let times = std::sync::Mutex::new(Vec::new());
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = list.get(i) else { break };
                        let t = Instant::now();
                        let n = match mode.as_str() {
                            "buffered" => read_buffered(p, chunk as u64),
                            "unbuffered" => read_unbuffered(p, chunk),
                            "overlapped" => read_overlapped(p, chunk, qd),
                            m => panic!("unknown mode {m}"),
                        };
                        times.lock().unwrap().push(t.elapsed().as_secs_f64() * 1000.0);
                        bytes.fetch_add(n as u64, Ordering::Relaxed);
                    }
                });
            }
        });
        let secs = t0.elapsed().as_secs_f64();
        let mut t = times.into_inner().unwrap();
        t.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mb = bytes.load(Ordering::Relaxed) as f64 / 1e6;
        println!(
            "{mode:>10} threads {threads:>2} chunk {chunk_mb:>2} MB qd {qd:>2}: {:>6.0} MB/s  {:>5.1} files/s  per file median {:>6.1} ms  max {:>6.1} ms",
            mb / secs,
            t.len() as f64 / secs,
            t[t.len() / 2],
            t[t.len() - 1]
        );
    }
}
