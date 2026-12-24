//! Noticing that a folder or a file changes, without listing the folder again.
//!
//! A folder being scanned into is watched with **change notifications**
//! (`ReadDirectoryChangesW`): one request waits on the server, which answers only when a file
//! appears, changes or goes. On SMB that is the protocol's CHANGE_NOTIFY (Windows servers and
//! Samba support it); while nothing changes it costs the server nothing. Some NAS file systems
//! don't support it or drop events, so callers also look up single files now and then
//! ([`stat_fresh`]): one small request each, never a listing.

use std::io;
use std::path::Path;
use std::time::Duration;

/// What happened to a file in a watched folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirChange {
    Added,
    Removed,
    Modified,
    /// Renamed away from this name.
    RenamedFrom,
    /// Renamed to this name.
    RenamedTo,
}

/// What [`DirWatch::wait`] saw.
#[derive(Debug, PartialEq, Eq)]
pub enum Changes {
    /// Nothing within the time given.
    None,
    Events(Vec<(DirChange, String)>),
    /// Too many changes at once for the buffer: the caller must look for itself.
    Overflow,
}

/// Size and modification time of `path`, asked from the file system (or the server) itself:
/// `Ok(None)` if there is no such file. Opens it for its attributes only, which neither blocks
/// nor slows a writer (no data access, all sharing allowed, no oplock break), and which skips
/// the SMB client's cache of file information (paths asked by name can be ~10 s stale).
pub fn stat_fresh(path: &Path) -> io::Result<Option<(u64, u64)>> {
    let mut o = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_READ_ATTRIBUTES; FILE_SHARE_READ | WRITE | DELETE.
        o.access_mode(0x80).share_mode(7);
    }
    #[cfg(not(windows))]
    o.read(true);
    let m = match o.open(path).and_then(|f| f.metadata()) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !m.is_file() {
        return Ok(None);
    }
    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    Ok(Some((m.len(), mtime)))
}

#[cfg(windows)]
pub use win::DirWatch;

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

    /// Notification buffer: 64 KB is the most SMB carries in one answer.
    const BUF_WORDS: usize = 16 * 1024;

    /// Change notifications for one folder (not its subfolders). Holds the folder open (all
    /// sharing allowed, so others can still rename or delete files in it).
    pub struct DirWatch {
        dir: HANDLE,
        // Boxed: the request in flight writes to these addresses.
        overlapped: Box<OVERLAPPED>,
        buf: Box<[u32; BUF_WORDS]>,
        pending: bool,
    }

    // SAFETY: the handles are owned by this value and only used through `&mut self`.
    unsafe impl Send for DirWatch {}

    impl DirWatch {
        /// Start watching `dir`. Fails where the file system does not support notifications.
        pub fn new(dir: &Path) -> io::Result<DirWatch> {
            let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: NUL-terminated path; the handle is closed on drop.
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: zero is OVERLAPPED's documented initial state.
            let mut overlapped: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
            // SAFETY: manual-reset, unnamed event.
            overlapped.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if overlapped.hEvent.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: opened above.
                unsafe { CloseHandle(h) };
                return Err(e);
            }
            let mut w = DirWatch { dir: h, overlapped, buf: Box::new([0; BUF_WORDS]), pending: false };
            w.issue()?;
            Ok(w)
        }

        fn issue(&mut self) -> io::Result<()> {
            // SAFETY: our event.
            unsafe { ResetEvent(self.overlapped.hEvent) };
            // SAFETY: the buffer and OVERLAPPED are boxed and outlive the request (awaited or
            // cancelled in drop).
            let ok = unsafe {
                ReadDirectoryChangesW(
                    self.dir,
                    self.buf.as_mut_ptr().cast(),
                    (BUF_WORDS * 4) as u32,
                    0,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE,
                    std::ptr::null_mut(),
                    &mut *self.overlapped,
                    None,
                )
            };
            if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            self.pending = true;
            Ok(())
        }

        /// Wait up to `timeout` for changes. An error means notifications stopped working
        /// (the share went away, or the server refused them).
        pub fn wait(&mut self, timeout: Duration) -> io::Result<Changes> {
            if !self.pending {
                self.issue()?;
            }
            // SAFETY: our event.
            let r = unsafe { WaitForSingleObject(self.overlapped.hEvent, timeout.as_millis().min(u32::MAX as u128 - 1) as u32) };
            if r != WAIT_OBJECT_0 {
                return Ok(Changes::None);
            }
            let mut got = 0u32;
            // SAFETY: the request was issued on `dir` with this OVERLAPPED.
            let ok = unsafe { GetOverlappedResult(self.dir, &*self.overlapped, &mut got, 0) };
            self.pending = false;
            if ok == 0 {
                let e = unsafe { GetLastError() };
                if e == ERROR_NOTIFY_ENUM_DIR {
                    self.issue()?;
                    return Ok(Changes::Overflow);
                }
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            if got == 0 {
                self.issue()?;
                return Ok(Changes::Overflow);
            }
            let events = parse(&self.buf[..], got as usize);
            // Ask for the next ones right away, so nothing is missed while the caller works.
            self.issue()?;
            Ok(Changes::Events(events))
        }
    }

    fn parse(buf: &[u32], len: usize) -> Vec<(DirChange, String)> {
        // SAFETY: viewing the u32 buffer as bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len.min(buf.len() * 4)) };
        let mut out = Vec::new();
        let mut at = 0usize;
        while at + 12 <= bytes.len() {
            let word = |o: usize| u32::from_le_bytes(bytes[at + o..at + o + 4].try_into().expect("4 bytes"));
            let (next, action, name_len) = (word(0) as usize, word(4), word(8) as usize);
            let name_at = at + 12;
            if name_at + name_len > bytes.len() {
                break;
            }
            let wide: Vec<u16> = bytes[name_at..name_at + name_len].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            let name = std::ffi::OsString::from_wide(&wide).to_string_lossy().into_owned();
            let change = match action {
                FILE_ACTION_ADDED => Some(DirChange::Added),
                FILE_ACTION_REMOVED => Some(DirChange::Removed),
                FILE_ACTION_MODIFIED => Some(DirChange::Modified),
                FILE_ACTION_RENAMED_OLD_NAME => Some(DirChange::RenamedFrom),
                FILE_ACTION_RENAMED_NEW_NAME => Some(DirChange::RenamedTo),
                _ => None,
            };
            if let Some(c) = change {
                out.push((c, name));
            }
            if next == 0 {
                break;
            }
            at += next;
        }
        out
    }

    impl Drop for DirWatch {
        fn drop(&mut self) {
            // SAFETY: cancel our request and wait for it to finish before the buffer goes.
            unsafe {
                if self.pending {
                    CancelIoEx(self.dir, &*self.overlapped);
                    let mut got = 0u32;
                    GetOverlappedResult(self.dir, &*self.overlapped, &mut got, 1);
                }
                CloseHandle(self.overlapped.hEvent);
                CloseHandle(self.dir);
            }
        }
    }
}

/// Change notifications are Windows-only here; elsewhere callers poll.
#[cfg(not(windows))]
pub struct DirWatch;

#[cfg(not(windows))]
impl DirWatch {
    pub fn new(_dir: &Path) -> io::Result<DirWatch> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn wait(&mut self, timeout: Duration) -> io::Result<Changes> {
        std::thread::sleep(timeout);
        Ok(Changes::None)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn sees_files_appear_change_and_go() {
        let dir = std::env::temp_dir().join(format!("lantern-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = DirWatch::new(&dir).unwrap();
        assert_eq!(w.wait(Duration::from_millis(50)).unwrap(), Changes::None);
        let f = dir.join("shot.0001.dpx");
        std::fs::write(&f, b"abc").unwrap();
        let mut seen = Vec::new();
        for _ in 0..20 {
            if let Changes::Events(e) = w.wait(Duration::from_millis(100)).unwrap() {
                seen.extend(e);
            }
            if seen.iter().any(|(c, n)| *c == DirChange::Added && n == "shot.0001.dpx") {
                break;
            }
        }
        assert!(seen.iter().any(|(c, n)| *c == DirChange::Added && n == "shot.0001.dpx"), "{seen:?}");
        assert_eq!(stat_fresh(&f).unwrap().map(|s| s.0), Some(3));
        std::fs::remove_file(&f).unwrap();
        let mut gone = false;
        for _ in 0..20 {
            if let Changes::Events(e) = w.wait(Duration::from_millis(100)).unwrap() {
                gone |= e.iter().any(|(c, n)| *c == DirChange::Removed && n == "shot.0001.dpx");
            }
            if gone {
                break;
            }
        }
        assert!(gone);
        assert_eq!(stat_fresh(&f).unwrap(), None);
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
