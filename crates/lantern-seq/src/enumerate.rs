//! Directory listing tuned for network shares.
//!
//! On Windows this uses `FindFirstFileExW` with `FindExInfoBasic` (skips 8.3 short names) and
//! `FIND_FIRST_EX_LARGE_FETCH` (bigger SMB query buffers, so fewer round trips). It also passes a
//! wildcard, so the server filters out unrelated files. That is far fewer network round trips
//! than a stat per file.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// Calls `f` for every entry name matching `glob` in `dir`; stops when `f` returns false.
pub fn list_dir(dir: &Path, glob: &str, f: &mut dyn FnMut(&OsStr) -> bool) -> io::Result<()> {
    list_dir_sized(dir, glob, &mut |name, _| f(name))
}

/// Like [`list_dir`], with each file's size (the listing has it: no stat per file).
pub fn list_dir_sized(dir: &Path, glob: &str, f: &mut dyn FnMut(&OsStr, u64) -> bool) -> io::Result<()> {
    list_entries(dir, glob, &mut |name, e| e.is_dir || f(name, e.size))
}

/// What the directory listing says about an entry, without a stat.
#[derive(Clone, Copy, Debug, Default)]
pub struct RawEntry {
    pub is_dir: bool,
    /// Hidden or system attribute (Windows), or a dot name.
    pub hidden: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Every entry matching `glob` in `dir`, folders included (but not `.` and `..`); stops when
/// `f` returns false.
#[cfg(windows)]
pub fn list_entries(dir: &Path, glob: &str, f: &mut dyn FnMut(&OsStr, RawEntry) -> bool) -> io::Result<()> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_LARGE_FETCH, FindClose,
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
    };

    let query = if dir.as_os_str().is_empty() { Path::new(".").join(glob) } else { dir.join(glob) };
    let wide: Vec<u16> = query.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: plain Win32 calls with a NUL-terminated path and a zeroed out-struct; the handle
    // is closed on every path out of this block.
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let handle = FindFirstFileExW(
            wide.as_ptr(),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        );
        if handle == INVALID_HANDLE_VALUE {
            let err = GetLastError();
            return if err == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(io::Error::from_raw_os_error(err as i32)) };
        }
        loop {
            let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            let wname = &data.cFileName[..len];
            let dots = wname == [b'.' as u16] || wname == [b'.' as u16, b'.' as u16];
            if !dots {
                let name = OsString::from_wide(wname);
                let attrs = data.dwFileAttributes;
                // FILETIME: 100 ns ticks since 1601-01-01.
                let ticks = (u64::from(data.ftLastWriteTime.dwHighDateTime) << 32) | u64::from(data.ftLastWriteTime.dwLowDateTime);
                const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
                let modified = ticks
                    .checked_sub(UNIX_EPOCH_TICKS)
                    .map(|t| SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(t.saturating_mul(100)));
                let e = RawEntry {
                    is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
                    hidden: attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 || wname.first() == Some(&(b'.' as u16)),
                    size: (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow),
                    modified,
                };
                if !f(&name, e) {
                    break;
                }
            }
            if FindNextFileW(handle, &mut data) == 0 {
                break;
            }
        }
        FindClose(handle);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn list_entries(dir: &Path, glob: &str, f: &mut dyn FnMut(&OsStr, RawEntry) -> bool) -> io::Result<()> {
    // Only "*" and "prefix*suffix" globs are used.
    let (pre, suf) = glob.split_once('*').unwrap_or((glob, ""));
    for entry in std::fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })? {
        let entry = entry?;
        let name = entry.file_name();
        let n = name.to_string_lossy();
        if !(n.starts_with(pre) && n.ends_with(suf)) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let e = RawEntry { is_dir: meta.is_dir(), hidden: n.starts_with('.'), size: meta.len(), modified: meta.modified().ok() };
        if !f(&name, e) {
            break;
        }
    }
    Ok(())
}

/// Drive roots (`C:\`, `Z:\` ...) from the drive bitmask: no I/O, so a disconnected network
/// drive cannot stall it.
#[cfg(windows)]
pub fn drives() -> Vec<std::path::PathBuf> {
    // SAFETY: no arguments.
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| std::path::PathBuf::from(format!("{}:\\", (b'A' + i) as char))).collect()
}

#[cfg(not(windows))]
pub fn drives() -> Vec<std::path::PathBuf> {
    vec![std::path::PathBuf::from("/")]
}
