//! Single instance: a second launch hands its file to the running Lantern and exits.
//!
//! The first Lantern creates a per-user, per-session named pipe. A later launch connects to it,
//! sends its paths and exits within milliseconds, so only the first launch pays for window and
//! GPU start-up (~0.5–0.8 s). The pipe is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so when
//! two launches race exactly one becomes the server and the other forwards to it.
//!
//! Message: `LNT1` followed by each path as UTF-16LE, each terminated by a 0 unit. UTF-16 keeps
//! any Windows path intact. An empty list just brings the running window to the front.

use std::path::PathBuf;

const MAGIC: &[u8; 4] = b"LNT1";
/// Upper bound for one message; anything larger is ignored.
const MAX_MESSAGE: usize = 1 << 20;

pub fn encode(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for p in paths {
        for u in wide(p.as_os_str()) {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&[0, 0]);
    }
    out
}

pub fn decode(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let body = bytes.strip_prefix(MAGIC)?;
    if body.len() % 2 != 0 || bytes.len() > MAX_MESSAGE {
        return None;
    }
    let units: Vec<u16> = body.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let (last, paths) = units.split_last().map_or((None, &units[..0]), |(l, rest)| (Some(*l), rest));
    if last.is_some_and(|l| l != 0) {
        return None; // truncated
    }
    Some(paths.split(|&u| u == 0).filter(|p| !p.is_empty()).map(path_from_wide).collect())
}

#[cfg(windows)]
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().collect()
}

#[cfg(windows)]
fn path_from_wide(w: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    std::ffi::OsString::from_wide(w).into()
}

#[cfg(not(windows))]
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.to_string_lossy().encode_utf16().collect()
}

#[cfg(not(windows))]
fn path_from_wide(w: &[u16]) -> PathBuf {
    String::from_utf16_lossy(w).into()
}

pub enum Start {
    /// This process is the Lantern instance. `None` if the pipe could not be created (then every
    /// launch simply runs on its own, as before).
    Primary(Option<Listener>),
    /// The paths went to the running instance; this process should exit.
    Forwarded,
}

#[cfg(not(windows))]
pub struct Listener;

#[cfg(not(windows))]
pub fn start(_paths: &[PathBuf]) -> Start {
    Start::Primary(None)
}

#[cfg(not(windows))]
impl Listener {
    pub fn serve(self, _on_message: impl FnMut(Vec<PathBuf>) + Send + 'static) {}
}

#[cfg(not(windows))]
pub fn bring_to_front(_hwnd: isize) {}

#[cfg(windows)]
pub use win::{Listener, bring_to_front, start};

#[cfg(windows)]
mod win {
    use std::path::PathBuf;
    use std::ptr::null;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_WRITE, GetLastError, HANDLE,
        HWND, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };

    use super::{MAX_MESSAGE, Start, decode, encode};

    /// The server end of the pipe, waiting to be served on its own thread.
    pub struct Listener {
        handle: usize,
    }

    /// `\\.\pipe\lantern-<session>-<user>`: one Lantern per user and logon session.
    fn pipe_name() -> Vec<u16> {
        let mut session = 0u32;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        let user: String = std::env::var("USERNAME")
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        format!(r"\\.\pipe\lantern-{session}-{user}").encode_utf16().chain([0]).collect()
    }

    pub fn start(paths: &[PathBuf]) -> Start {
        let name = pipe_name();
        let message = encode(paths);
        // Two rounds cover the race where another launch creates the pipe between our attempts.
        for _ in 0..2 {
            if send(&name, &message) {
                return Start::Forwarded;
            }
            let handle = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    0,
                    64 << 10,
                    0,
                    null(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Start::Primary(Some(Listener { handle: handle as usize }));
            }
        }
        Start::Primary(None)
    }

    /// Try to hand `message` to a running instance. False if there is none.
    fn send(name: &[u16], message: &[u8]) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let h = unsafe { CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, null(), OPEN_EXISTING, 0, null_mut_handle()) };
            if h != INVALID_HANDLE_VALUE {
                // We were started by the user's click, so we may pass the right to take the
                // foreground on to the running instance.
                unsafe { AllowSetForegroundWindow(ASFW_ANY) };
                let ok = write_all(h, message);
                unsafe { CloseHandle(h) };
                return ok;
            }
            match unsafe { GetLastError() } {
                // The instance is busy with another launch; wait for it briefly.
                ERROR_PIPE_BUSY if Instant::now() < deadline => unsafe {
                    WaitNamedPipeW(name.as_ptr(), 250);
                },
                // ERROR_FILE_NOT_FOUND: no Lantern running. Anything else: run on our own.
                _ => return false,
            }
        }
    }

    fn null_mut_handle() -> HANDLE {
        std::ptr::null_mut()
    }

    fn write_all(h: HANDLE, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let mut written = 0u32;
            let n = data.len().min(1 << 16) as u32;
            if unsafe { WriteFile(h, data.as_ptr(), n, &mut written, std::ptr::null_mut()) } == 0 || written == 0 {
                return false;
            }
            data = &data[written as usize..];
        }
        true
    }

    impl Listener {
        /// Serve the pipe on a background thread, calling `on_message` for each launch.
        pub fn serve(self, mut on_message: impl FnMut(Vec<PathBuf>) + Send + 'static) {
            let handle = self.handle;
            std::thread::Builder::new()
                .name("lantern-instance".into())
                .spawn(move || {
                    let h = handle as HANDLE;
                    let mut buf = vec![0u8; 64 << 10];
                    loop {
                        let connected = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0
                            || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                        if connected {
                            let mut msg = Vec::new();
                            loop {
                                let mut read = 0u32;
                                let ok = unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut()) };
                                if ok == 0 || read == 0 {
                                    break; // the client closed its end: message complete
                                }
                                msg.extend_from_slice(&buf[..read as usize]);
                                if msg.len() > MAX_MESSAGE {
                                    break;
                                }
                            }
                            if let Some(paths) = decode(&msg) {
                                on_message(paths);
                            }
                        }
                        unsafe { DisconnectNamedPipe(h) };
                    }
                })
                .expect("spawn instance thread");
        }
    }

    /// Restore (if minimised) and focus the window. Works from any thread, so a hand-over does
    /// not wait for the UI to repaint (a minimised window may not repaint at all).
    pub fn bring_to_front(hwnd: isize) {
        let hwnd = hwnd as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrip() {
        let paths: Vec<PathBuf> = vec![
            r"U:\scans\reel1\reel1_0090123.dpx".into(),
            r"\\server\share\Ümlaut ß\日本\frame 0001.dpx".into(),
        ];
        assert_eq!(decode(&encode(&paths)).unwrap(), paths);
        assert_eq!(decode(&encode(&[])).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(b"").is_none());
        assert!(decode(b"XXXX\0\0").is_none());
        let mut m = encode(&[PathBuf::from("a.dpx")]);
        m.pop(); // odd length
        assert!(decode(&m).is_none());
        m.pop(); // truncated: last path not terminated
        assert!(decode(&m).is_none());
    }
}
