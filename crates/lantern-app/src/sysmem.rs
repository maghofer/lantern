//! System queries: memory (sets the default cache budget) and process start time (for tracing).

#[cfg(windows)]
pub fn total_physical_bytes() -> Option<usize> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zeroed out-struct with its size field set, as the API requires.
    unsafe {
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut m) != 0).then_some(m.ullTotalPhys as usize)
    }
}

#[cfg(not(windows))]
pub fn total_physical_bytes() -> Option<usize> {
    None
}

/// Time from the OS creating this process until now (covers loading DLLs before `main`).
#[cfg(windows)]
pub fn process_age() -> Option<std::time::Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    // SAFETY: plain out-parameters; the pseudo handle of the current process needs no closing.
    unsafe {
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
        if GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) == 0 {
            return None;
        }
        GetSystemTimeAsFileTime(&mut now);
        // FILETIME counts 100 ns units.
        Some(std::time::Duration::from_nanos(ticks(now).checked_sub(ticks(created))? * 100))
    }
}

#[cfg(not(windows))]
pub fn process_age() -> Option<std::time::Duration> {
    None
}
