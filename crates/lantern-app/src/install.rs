//! Installing an update over the running Lantern: `update.rs` finds it, this gets it onto the disk
//! and runs it.
//!
//! A program cannot be replaced while it runs, so Lantern copies itself to `%TEMP%\Lantern-update`,
//! next to the installer, starts that copy with [`HELPER_ARG`] and closes. The copy ([`helper`])
//! waits for that, runs the installer (per user, only a progress window) and starts the new Lantern,
//! which learns from [`RESULT_VAR`] how it went ([`after_update`]) and tidies up.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use lantern_signature::Key;

/// `lantern.exe --install-update <process to wait for> <msi> <lantern.exe to start after>`
pub const HELPER_ARG: &str = "--install-update";
/// What Windows Installer returned, for the Lantern started after it.
const RESULT_VAR: &str = "LANTERN_UPDATE_RESULT";

/// An installer of a release on GitHub.
#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    pub host: String,
    pub path: String,
    /// `Lantern-1.2.3.msi`
    pub file: String,
    pub size: u64,
    /// GitHub's own record of the file, from the list of releases.
    pub sha256: [u8; 32],
}

/// How far a download is, and the way to stop it.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub cancel: AtomicBool,
}

fn folder() -> PathBuf {
    std::env::temp_dir().join("Lantern-update")
}

fn log_file() -> PathBuf {
    folder().join("install.log")
}

/// An empty folder for the installer.
fn fresh_folder() -> Result<PathBuf, String> {
    let dir = folder();
    // Earlier downloads are not needed any more.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Downloads the installer, checks it and its signature, and starts the helper (blocks). `Ok(false)`:
/// cancelled.
/// `step` is called whenever there is something new to show.
pub fn download(d: &Download, progress: &Progress, step: impl Fn()) -> Result<bool, String> {
    alone()?;
    let key = Key::of_releases().ok_or("this Lantern was built without the key that updates are signed with")?;
    // First, because it is small: without it there is no need for the rest.
    let signature = crate::http::get(&d.host, &format!("{}{}", d.path, lantern_signature::SUFFIX), lantern_signature::MAX_SIZE, &mut |_| true)
        .map_err(|e| format!("cannot get the signature of {}: {e}", d.file))?;
    let mut shown = 0;
    let got = crate::http::get(&d.host, &d.path, d.size as usize, &mut |n| {
        progress.done.store(n as u64, Ordering::Relaxed);
        let percent = n as u64 * 100 / d.size.max(1);
        if percent != shown {
            shown = percent;
            step();
        }
        !progress.cancel.load(Ordering::Relaxed)
    });
    if progress.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let bytes = got?;
    verify(&bytes, d, &String::from_utf8_lossy(&signature), &key)?;
    let msi = fresh_folder()?.join(&d.file);
    std::fs::write(&msi, &bytes).map_err(|e| format!("cannot write {}: {e}", msi.display()))?;
    start_helper(&msi)?;
    Ok(true)
}

/// The same with an installer from a release folder.
pub fn copy(msi: &Path) -> Result<bool, String> {
    alone()?;
    let local = fresh_folder()?.join(msi.file_name().ok_or("no installer name")?);
    std::fs::copy(msi, &local).map_err(|e| format!("cannot copy {}: {e}", msi.display()))?;
    start_helper(&local)?;
    Ok(true)
}

/// Whether these are the very bytes GitHub has in its list of releases, and signed by Lantern's
/// maintainer. The checksum catches a damaged download and says so; only the signature is worth
/// something against someone who can change the release.
fn verify(bytes: &[u8], d: &Download, signature: &str, key: &Key) -> Result<(), String> {
    if bytes.len() as u64 != d.size {
        return Err(format!("the download of {} is not complete ({} of {} bytes)", d.file, bytes.len(), d.size));
    }
    if sha256(bytes)? != d.sha256 {
        return Err(format!("the download of {} does not match its checksum, so it was not installed", d.file));
    }
    key.check(&d.file, bytes, signature).map_err(|e| format!("{e}, so it was not installed"))
}

/// `sha256:<64 hex digits>`, as GitHub writes it.
pub fn parse_digest(s: &str) -> Option<[u8; 32]> {
    let hex = s.strip_prefix("sha256:")?.as_bytes();
    if hex.len() != 64 {
        return None;
    }
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = [0; 32];
    for (o, [high, low]) in out.iter_mut().zip(hex.as_chunks().0) {
        *o = digit(*high)? << 4 | digit(*low)?;
    }
    Some(out)
}

/// Whether the running lantern.exe is the one the installer put there. Only that one can be
/// replaced by running a newer installer.
pub fn installed_here() -> bool {
    let (Some(folder), Ok(exe)) = (crate::filetypes::install_folder(), std::env::current_exe()) else { return false };
    exe.parent().is_some_and(|dir| same_path(dir, Path::new(&folder)))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let plain = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
        s.trim_start_matches(r"\\?\").trim_end_matches('\\').to_string()
    };
    plain(a) == plain(b)
}

/// Another window of the same program would keep its files in use.
fn alone() -> Result<(), String> {
    match other_windows() {
        0 => Ok(()),
        1 => Err("another Lantern window is open; close it and try again".into()),
        n => Err(format!("{n} other Lantern windows are open; close them and try again")),
    }
}

/// `msiexec`'s arguments, as it wants them (quotes around the path only).
fn msi_args(msi: &Path, log: &Path) -> String {
    format!("/i \"{}\" /passive /norestart /l* \"{}\"", msi.display(), log.display())
}

/// Windows Installer's exit code in words; `None` when the update is in.
fn failure(code: i32) -> Option<String> {
    Some(match code {
        // 3010: done, a restart of Windows completes it.
        0 | 3010 | 1641 => return None,
        1602 => "The update was cancelled.".into(),
        1618 => "The update was not installed: Windows is busy with another installation. Try again when it is done.".into(),
        _ => format!("The update was not installed (Windows Installer error {code}). Details are in {}.", log_file().display()),
    })
}

/// At every start: how the update went, if this start comes from one. A sentence for the top bar if
/// it failed. Tidies up in the background if it did not.
pub fn after_update() -> Option<String> {
    let code = std::env::var(RESULT_VAR).ok()?;
    // SAFETY: called first thing in `main`, before any other thread is started.
    unsafe { std::env::remove_var(RESULT_VAR) };
    let failed = failure(code.parse().unwrap_or(-1));
    if failed.is_none() {
        let _ = std::thread::Builder::new().name("update-tidy".into()).spawn(|| {
            // The helper is about to end; until then its exe cannot be deleted.
            for _ in 0..10 {
                std::thread::sleep(Duration::from_secs(3));
                if std::fs::remove_dir_all(folder()).is_ok() {
                    break;
                }
            }
        });
    }
    failed
}

/// Starts a copy of this program that installs `msi` once this process has ended.
#[cfg(windows)]
fn start_helper(msi: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find lantern.exe: {e}"))?;
    let helper = msi.with_file_name("lantern-update.exe");
    std::fs::copy(&exe, &helper).map_err(|e| format!("cannot write {}: {e}", helper.display()))?;
    std::process::Command::new(&helper)
        .arg(HELPER_ARG)
        .arg(std::process::id().to_string())
        .args([msi, &exe])
        // Not the installation folder, which would then be in use.
        .current_dir(folder())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot start the installer: {e}"))
}

#[cfg(not(windows))]
fn start_helper(_msi: &Path) -> Result<(), String> {
    Err("updates install on Windows only".into())
}

/// What the copy in `%TEMP%` does instead of being Lantern; `args` are those after [`HELPER_ARG`].
#[cfg(windows)]
pub fn helper(args: &[OsString]) {
    use std::os::windows::process::CommandExt;
    let [pid, msi, exe] = args else { return };
    if let Some(pid) = pid.to_str().and_then(|p| p.parse().ok()) {
        wait_for(pid);
    }
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    let code = std::process::Command::new(system.join("msiexec.exe"))
        .raw_arg(msi_args(Path::new(msi), &log_file()))
        .status()
        .map_or(-1, |s| s.code().unwrap_or(-1));
    // In any case: a failed installation leaves the old Lantern in place.
    let mut lantern = std::process::Command::new(exe);
    lantern.env(RESULT_VAR, code.to_string());
    // Not the helper's own folder, which the new Lantern deletes.
    if let Some(dir) = Path::new(exe).parent() {
        lantern.current_dir(dir);
    }
    if let Err(e) = lantern.spawn() {
        let why = failure(code).unwrap_or_default();
        crate::tell(&format!("Lantern could not be started after the update: {e}\n\n{why}"));
    }
}

#[cfg(not(windows))]
pub fn helper(_args: &[OsString]) {}

/// Until the process has ended, however long it takes: it may be asking whether to save markers.
#[cfg(windows)]
fn wait_for(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    // SAFETY: the handle is checked, waited on and closed once.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        // Null: it has ended already.
        if !h.is_null() {
            WaitForSingleObject(h, INFINITE);
            CloseHandle(h);
        }
    }
}

/// How many other processes run this lantern.exe.
#[cfg(windows)]
fn other_windows() -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    let Ok(exe) = std::env::current_exe() else { return 0 };
    let name: Vec<u16> = exe.file_name().unwrap_or_default().to_string_lossy().to_lowercase().encode_utf16().collect();
    let runs_exe = |pid: u32| {
        // SAFETY: the handle is checked and closed; the buffer's length is passed along.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut buf = vec![0u16; 32 << 10];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            ok && same_path(Path::new(&String::from_utf16_lossy(&buf[..len as usize])), &exe)
        }
    };
    let mut n = 0;
    // SAFETY: a zeroed entry with its size set, as the API requires; the snapshot is closed once.
    unsafe {
        let all = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if all == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(all, &mut e) != 0;
        while more {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let same_name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase().encode_utf16().eq(name.iter().copied());
            if same_name && e.th32ProcessID != std::process::id() && runs_exe(e.th32ProcessID) {
                n += 1;
            }
            more = Process32NextW(all, &mut e) != 0;
        }
        CloseHandle(all);
    }
    n
}

#[cfg(not(windows))]
fn other_windows() -> usize {
    0
}

/// Windows' own SHA-256.
#[cfg(windows)]
fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut out = [0u8; 32];
    let len = u32::try_from(data.len()).map_err(|_| "the installer is too large")?;
    // SAFETY: both buffers are passed with their lengths; no key.
    let r = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, data.as_ptr(), len, out.as_mut_ptr(), 32) };
    if r == 0 { Ok(out) } else { Err(format!("cannot compute the checksum (Windows error {r:#x})")) }
}

#[cfg(not(windows))]
fn sha256(_data: &[u8]) -> Result<[u8; 32], String> {
    Err("only on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of "abc" (FIPS 180-2).
    const ABC: &str = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn download_of(size: u64) -> Download {
        Download { host: "example.org".into(), path: "/x".into(), file: "Lantern-9.0.0.msi".into(), size, sha256: parse_digest(ABC).unwrap() }
    }

    #[test]
    fn digests() {
        assert_eq!(parse_digest(ABC).unwrap()[..3], [0xba, 0x78, 0x16]);
        assert_eq!(parse_digest(&ABC.to_uppercase().replace("SHA", "sha")), parse_digest(ABC));
        for bad in ["", "sha256:", &ABC[7..], &ABC[..70], &ABC.replace("ba78", "zz78"), &ABC.replace("sha256", "sha512"), &format!("{ABC}00")] {
            assert_eq!(parse_digest(bad), None, "{bad}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn only_the_very_file_is_installed() {
        let (key, signature) = signed(b"abc", "Lantern-9.0.0.msi");
        let verify = |bytes: &[u8]| verify(bytes, &download_of(3), &signature, &key);
        assert_eq!(verify(b"abc"), Ok(()));
        assert!(verify(b"abd").unwrap_err().contains("checksum"));
        assert!(verify(b"ab").unwrap_err().contains("2 of 3 bytes"));
        assert!(verify(b"").is_err());
    }

    /// A new key, and its signature of `bytes` as `file`.
    fn signed(bytes: &[u8], file: &str) -> (Key, String) {
        let pair = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519).unwrap();
        let s = minisign::sign(None, &pair.sk, bytes, Some(&lantern_signature::comment(file)), None).unwrap();
        (Key::parse(&pair.pk.to_box().unwrap().into_string()).unwrap(), s.into_string())
    }

    /// What someone could do who has the GitHub account but not the key: the checksum fits every time.
    #[test]
    #[cfg(windows)]
    fn the_right_checksum_is_not_enough() {
        let d = download_of(3);
        let (key, good) = signed(b"abc", &d.file);
        assert_eq!(verify(b"abc", &d, &good, &key), Ok(()));
        let (_, foreign) = signed(b"abc", &d.file);
        let mut refused = vec![verify(b"abc", &d, "", &key), verify(b"abc", &d, "Not Found", &key), verify(b"abc", &d, &foreign, &key)];
        // An older installer with its own signature, offered as the new version.
        let (key, old) = signed(b"abc", "Lantern-8.0.0.msi");
        refused.push(verify(b"abc", &d, &old, &key));
        for r in refused {
            assert!(r.unwrap_err().ends_with("so it was not installed"));
        }
    }

    #[test]
    fn paths_are_the_same_whatever_their_spelling() {
        assert!(same_path(Path::new(r"C:\Users\A\Programs\Lantern"), Path::new(r"c:\users\a\programs\LANTERN\")));
        assert!(same_path(Path::new(r"\\?\C:\Lantern"), Path::new("C:/Lantern")));
        assert!(!same_path(Path::new(r"C:\Lantern"), Path::new(r"C:\Lantern2")));
    }

    #[test]
    fn what_windows_installer_says() {
        assert_eq!((failure(0), failure(3010)), (None, None));
        assert!(failure(1602).unwrap().contains("cancelled"));
        assert!(failure(1603).unwrap().contains("error 1603"));
    }

    #[test]
    fn installer_arguments() {
        let args = msi_args(Path::new(r"C:\Users\O'Neil B\Lantern-9.0.0.msi"), Path::new(r"C:\T\install.log"));
        assert_eq!(args, r#"/i "C:\Users\O'Neil B\Lantern-9.0.0.msi" /passive /norestart /l* "C:\T\install.log""#);
    }

    #[test]
    #[cfg(windows)]
    fn finds_other_windows_of_the_same_program() {
        // The test program itself, started again with a test that only waits.
        let before = other_windows();
        let mut other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "install::tests::waits", "--ignored"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let n = other_windows();
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!((n, other_windows()), (before + 1, before));
    }

    #[test]
    #[ignore = "only for finds_other_windows_of_the_same_program"]
    fn waits() {
        std::thread::sleep(Duration::from_secs(20));
    }
}
