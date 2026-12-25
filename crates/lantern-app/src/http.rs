//! One small HTTPS request through Windows' own client (WinHTTP: the system's proxy settings and
//! certificates, no further packages). Blocks: only for background threads.

/// The body of `https://<host><path>`, at most `max` bytes. The error is a sentence for the user.
/// `more` is told the bytes read so far; it returns whether to go on. Redirects are followed, but
/// never to an address without encryption (WinHTTP's default).
#[cfg(windows)]
pub fn get(host: &str, path: &str, max: usize, more: &mut dyn FnMut(usize) -> bool) -> Result<Vec<u8>, String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;

    struct Handle(*mut core::ffi::c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: a handle WinHTTP returned, closed once.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    // Right after a failed call, on the same thread.
    let failed = || {
        // SAFETY: no arguments.
        let code = unsafe { GetLastError() };
        match code {
            ERROR_WINHTTP_NAME_NOT_RESOLVED | ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_TIMEOUT | ERROR_WINHTTP_CONNECTION_ERROR => {
                format!("no connection to {host}")
            }
            _ => format!("the request to {host} failed (Windows error {code})"),
        }
    };
    let handle = |h: *mut core::ffi::c_void| if h.is_null() { Err(failed()) } else { Ok(Handle(h)) };
    let ok = |r: i32| if r == 0 { Err(failed()) } else { Ok(()) };

    // GitHub refuses requests without a program name.
    let agent = wide(concat!("Lantern/", env!("CARGO_PKG_VERSION")));
    let (whost, wpath, verb) = (wide(host), wide(path), wide("GET"));
    // SAFETY: every string is null-terminated and outlives its call, handles are checked before use
    // and closed in reverse order, and ReadData gets the length of the buffer it writes to.
    unsafe {
        let session = handle(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
        ok(WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 15_000))?;
        let connection = handle(WinHttpConnect(session.0, whost.as_ptr(), 443, 0))?;
        let request = handle(WinHttpOpenRequest(connection.0, verb.as_ptr(), wpath.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE))?;
        ok(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        ok(WinHttpReceiveResponse(request.0, null_mut()))?;
        let (mut status, mut len) = (0u32, 4u32);
        ok(WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &mut len,
            null_mut(),
        ))?;
        if status != 200 {
            return Err(format!("{host} answered with error {status}"));
        }
        let mut body = Vec::new();
        let mut chunk = [0u8; 64 << 10];
        loop {
            let mut read = 0u32;
            ok(WinHttpReadData(request.0, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut read))?;
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > max {
                return Err(format!("the answer from {host} is too long"));
            }
            if !more(body.len()) {
                return Err("cancelled".into());
            }
        }
    }
}

#[cfg(not(windows))]
pub fn get(_host: &str, _path: &str, _max: usize, _more: &mut dyn FnMut(usize) -> bool) -> Result<Vec<u8>, String> {
    Err("only on Windows".into())
}

#[cfg(test)]
mod tests {
    /// Needs the internet: `cargo test -p lantern-app http -- --ignored`
    #[test]
    #[ignore = "needs the internet"]
    fn asks_github() {
        let body = super::get("api.github.com", "/repos/rust-lang/rust/releases?per_page=3", 4 << 20, &mut |_| true).unwrap();
        let r = crate::update::newest_release(&body, "rust-lang/rust").map(|r| r.version);
        // Rust's tags have no "v", so none counts as a Lantern release, but the answer was read.
        assert_eq!(r, Err("there is no release on GitHub yet".into()));
        let e = super::get("api.github.com", "/repos/rust-lang/there-is-no-such-repository", 1 << 20, &mut |_| true).unwrap_err();
        assert_eq!(e, "api.github.com answered with error 404");
        let e = super::get("nothing-here.invalid", "/", 1 << 20, &mut |_| true).unwrap_err();
        assert_eq!(e, "no connection to nothing-here.invalid");
    }
}
