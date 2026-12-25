//! File types: making Lantern open DPX, EXR and the like when double-clicked, and its Explorer
//! context-menu entries, for the current user (HKCU, no admin rights).
//!
//! The installer (`installer/Lantern.wxs`) registers the same keys; this is the same thing from
//! inside the app (the settings window's "File types" page), for a copy that was not installed or
//! a choice made differently later. `groups_match_the_installer` keeps the two lists equal.
//!
//! What is written, under `HKCU\Software\Classes`:
//!
//! - always for a file type of an enabled group: `.ext\OpenWithProgids\<ProgID>`, which puts Lantern
//!   in "Open with" and makes it a candidate Windows can offer;
//! - for a group made the default: `.ext` (default) = the ProgID. Windows 10 and 11 keep an
//!   explicit choice the user made in Settings (`UserChoice`) over this; then it says "Open with".
//! - ProgIDs `Lantern.Image` and `Lantern.Movie` with the open command `"lantern.exe" "%1"`, and
//!   `Applications\lantern.exe` with `SupportedTypes`;
//! - the context menu: "Open sequence in Lantern" on folders, "Open with Lantern" on the file types.

use std::path::Path;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

/// A set of file types the user picks as a whole.
pub struct Group {
    /// Name in the installer's features (`Assoc<Id>`); the installer test reads it.
    #[allow(dead_code)]
    pub id: &'static str,
    pub title: &'static str,
    pub prog_id: &'static str,
    pub exts: &'static [&'static str],
}

pub const GROUPS: &[Group] = &[
    Group { id: "Seq", title: "Image sequences (.dpx, .exr, .cri)", prog_id: "Lantern.Image", exts: &["dpx", "exr", "cri"] },
    Group { id: "Img", title: "Other images (.tif, .tiff, .png, .jpg, .jpeg)", prog_id: "Lantern.Image", exts: &["tif", "tiff", "png", "jpg", "jpeg"] },
    Group { id: "Mov", title: "Movies (.mov, .mxf, .mp4, .mkv)", prog_id: "Lantern.Movie", exts: &["mov", "mxf", "mp4", "mkv"] },
];

/// The key all of this lives under.
pub const CLASSES: &str = r"Software\Classes";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// An open registry key (closed when dropped).
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegCreateKeyExW / RegOpenKeyExW and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn create(path: &str) -> Result<Key, String> {
    let mut h: HKEY = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path, an out handle, no security attributes.
    let r = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, std::ptr::null(), &mut h, std::ptr::null_mut()) };
    if r == ERROR_SUCCESS { Ok(Key(h)) } else { Err(format!("could not write HKCU\\{path} (error {r})")) }
}

fn open(path: &str) -> Option<Key> {
    let mut h: HKEY = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path and an out handle.
    let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, KEY_READ, &mut h) };
    (r == ERROR_SUCCESS).then_some(Key(h))
}

/// Set a string value of `path` (`name` `None`: the key's default value).
fn set(path: &str, name: Option<&str>, value: &str) -> Result<(), String> {
    let key = create(path)?;
    let (n, v) = (name.map(wide), wide(value));
    // SAFETY: the key is open for writing; `v` is a NUL-terminated UTF-16 string of `len` bytes.
    let r = unsafe { RegSetValueExW(key.0, n.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
    if r == ERROR_SUCCESS { Ok(()) } else { Err(format!("could not write HKCU\\{path} (error {r})")) }
}

/// A string value of `path`, if it is there.
fn get(path: &str, name: Option<&str>) -> Option<String> {
    let key = open(path)?;
    let n = name.map(wide);
    let np = n.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
    let mut len = 0u32;
    // SAFETY: first call asks for the size, the second reads into a buffer of that size.
    unsafe {
        if RegQueryValueExW(key.0, np, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), &mut len) != ERROR_SUCCESS || len == 0 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        if RegQueryValueExW(key.0, np, std::ptr::null(), std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) != ERROR_SUCCESS {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Delete a key and everything under it (nothing if it is not there).
fn delete_tree(path: &str) {
    // SAFETY: a NUL-terminated path under HKCU.
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(path).as_ptr()) };
}

/// The folder the installer put Lantern in (it writes this itself, see `installer/Lantern.wxs`).
pub fn install_folder() -> Option<String> {
    get(r"Software\Lantern", Some("InstallFolder"))
}

fn quoted(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// The ProgIDs and the application entry, for the file types of `group` (idempotent).
fn register_progid(root: &str, group: &Group, exe: &Path) -> Result<(), String> {
    let (title, cmd) = if group.prog_id == "Lantern.Movie" { ("Lantern movie", quoted(exe)) } else { ("Lantern image", quoted(exe)) };
    let p = format!("{root}\\{}", group.prog_id);
    set(&p, None, title)?;
    set(&format!("{p}\\DefaultIcon"), None, &format!("{},0", exe.display()))?;
    set(&format!("{p}\\shell\\open\\command"), None, &format!("{cmd} \"%1\""))?;
    let app = format!("{root}\\Applications\\lantern.exe");
    set(&app, Some("FriendlyAppName"), "Lantern")?;
    set(&format!("{app}\\shell\\open\\command"), None, &format!("{cmd} \"%1\""))?;
    for e in group.exts {
        set(&format!("{app}\\SupportedTypes"), Some(&format!(".{e}")), "")?;
        set(&format!("{root}\\.{e}\\OpenWithProgids"), Some(group.prog_id), "")?;
    }
    Ok(())
}

/// Make Lantern the default for the file types of `group` (`true`), or only one of the programs
/// "Open with" lists (`false`; the default is given up only if it was Lantern's).
pub fn set_default(root: &str, group: &Group, on: bool, exe: &Path) -> Result<(), String> {
    register_progid(root, group, exe)?;
    for e in group.exts {
        let key = format!("{root}\\.{e}");
        if on {
            set(&key, None, group.prog_id)?;
        } else if get(&key, None).as_deref() == Some(group.prog_id)
            && let Some(k) = create(&key).ok()
        {
            // SAFETY: deleting the default value of a key we opened for writing.
            unsafe { windows_sys::Win32::System::Registry::RegDeleteValueW(k.0, std::ptr::null()) };
        }
    }
    notify();
    Ok(())
}

/// Is Lantern the default for all the file types of `group`?
pub fn is_default(root: &str, group: &Group) -> bool {
    group.exts.iter().all(|e| get(&format!("{root}\\.{e}"), None).as_deref() == Some(group.prog_id))
}

/// "Open with Lantern" on the file types, "Open sequence in Lantern" on folders.
pub fn set_context_menu(root: &str, on: bool, exe: &Path) -> Result<(), String> {
    let folder = format!("{root}\\Directory\\shell\\LanternOpen");
    if !on {
        delete_tree(&folder);
        for g in GROUPS {
            for e in g.exts {
                delete_tree(&format!("{root}\\SystemFileAssociations\\.{e}\\shell\\LanternOpen"));
            }
        }
        notify();
        return Ok(());
    }
    set(&folder, None, "Open sequence in Lantern")?;
    set(&folder, Some("Icon"), &format!("{},0", exe.display()))?;
    set(&format!("{folder}\\command"), None, &format!("{} \"%V\"", quoted(exe)))?;
    for g in GROUPS {
        for e in g.exts {
            let k = format!("{root}\\SystemFileAssociations\\.{e}\\shell\\LanternOpen");
            set(&k, None, "Open with Lantern")?;
            set(&k, Some("Icon"), &format!("{},0", exe.display()))?;
            set(&format!("{k}\\command"), None, &format!("{} \"%1\"", quoted(exe)))?;
        }
    }
    notify();
    Ok(())
}

pub fn context_menu_on(root: &str) -> bool {
    open(&format!("{root}\\Directory\\shell\\LanternOpen")).is_some()
}

/// Tell Explorer the associations changed (icons and "Open with" refresh).
fn notify() {
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    // SAFETY: no item pointers are passed for this event.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A private tree standing in for `Software\Classes`, removed afterwards.
    struct Scratch(String);
    impl Scratch {
        /// One per test (they run in parallel): `tag` keeps their trees apart.
        fn new(tag: &str) -> Scratch {
            Scratch(format!(r"Software\Lantern-test-{}-{tag}", std::process::id()))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            delete_tree(&self.0);
        }
    }

    #[test]
    fn a_group_can_be_made_the_default_and_given_up_again() {
        let s = Scratch::new("default");
        let exe = PathBuf::from(r"C:\Program Files\Lantern\lantern.exe");
        let g = &GROUPS[0];
        assert!(!is_default(&s.0, g));
        set_default(&s.0, g, true, &exe).unwrap();
        assert!(is_default(&s.0, g));
        assert_eq!(get(&format!(r"{}\Lantern.Image\shell\open\command", s.0), None).unwrap(), r#""C:\Program Files\Lantern\lantern.exe" "%1""#);
        assert_eq!(get(&format!(r"{}\Lantern.Image\DefaultIcon", s.0), None).unwrap(), r"C:\Program Files\Lantern\lantern.exe,0");
        assert!(open(&format!(r"{}\.dpx\OpenWithProgids", s.0)).is_some());
        assert!(open(&format!(r"{}\Applications\lantern.exe\SupportedTypes", s.0)).is_some());
        // Not the default any more, but still offered under "Open with".
        set_default(&s.0, g, false, &exe).unwrap();
        assert!(!is_default(&s.0, g));
        assert!(get(&format!(r"{}\.dpx", s.0), None).is_none());
        assert!(open(&format!(r"{}\.dpx\OpenWithProgids", s.0)).is_some());
        // A default that is another program's is left alone.
        set(&format!(r"{}\.exr", s.0), None, "Other.Viewer").unwrap();
        set_default(&s.0, g, false, &exe).unwrap();
        assert_eq!(get(&format!(r"{}\.exr", s.0), None).as_deref(), Some("Other.Viewer"));
        // The movies group uses its own ProgID.
        set_default(&s.0, &GROUPS[2], true, &exe).unwrap();
        assert!(is_default(&s.0, &GROUPS[2]) && get(&format!(r"{}\.mov", s.0), None).as_deref() == Some("Lantern.Movie"));
    }

    #[test]
    fn the_context_menu_goes_in_and_out() {
        let s = Scratch::new("menu");
        let exe = PathBuf::from(r"C:\L\lantern.exe");
        assert!(!context_menu_on(&s.0));
        set_context_menu(&s.0, true, &exe).unwrap();
        assert!(context_menu_on(&s.0));
        assert_eq!(get(&format!(r"{}\Directory\shell\LanternOpen\command", s.0), None).unwrap(), r#""C:\L\lantern.exe" "%V""#);
        assert_eq!(get(&format!(r"{}\SystemFileAssociations\.tif\shell\LanternOpen", s.0), None).as_deref(), Some("Open with Lantern"));
        set_context_menu(&s.0, false, &exe).unwrap();
        assert!(!context_menu_on(&s.0));
        assert!(open(&format!(r"{}\SystemFileAssociations\.tif\shell\LanternOpen", s.0)).is_none());
    }

    #[test]
    fn groups_cover_what_lantern_opens_and_match_the_installer() {
        // The installer's file-type groups are the same lists.
        let wxs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../installer/Lantern.wxs")).expect("installer/Lantern.wxs");
        for g in GROUPS {
            let feature = format!("Id=\"Assoc{}\"", g.id);
            assert!(wxs.contains(&feature), "the installer has no feature {feature}");
            let list = format!("<?define {}Exts = \"{}\" ?>", g.id, g.exts.join(";"));
            assert!(wxs.contains(&list), "the installer's list differs from the app's: expected {list}");
        }
        let all: Vec<&str> = GROUPS.iter().flat_map(|g| g.exts.iter().copied()).collect();
        assert!(wxs.contains(&format!("<?define AllExts = \"{}\" ?>", all.join(";"))), "AllExts differs");
        // Every extension is in one group only.
        let mut all: Vec<&str> = GROUPS.iter().flat_map(|g| g.exts.iter().copied()).collect();
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n);
    }
}
