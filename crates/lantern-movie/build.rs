//! Copy the FFmpeg DLLs (and FFmpeg-LICENSE.txt) next to the binaries (target\<profile>, and its
//! deps and examples folders), so tests, examples and lantern.exe find them without touching PATH.
//! The SDK comes from
//! scripts\get-ffmpeg.ps1; `FFMPEG_DLL_PATH` (set in .cargo\config.toml) points at its lib folder.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DLL_PATH");
    let Some(lib) = std::env::var_os("FFMPEG_DLL_PATH").map(PathBuf::from) else {
        println!("cargo:warning=FFMPEG_DLL_PATH is not set; run scripts\\get-ffmpeg.ps1");
        return;
    };
    let bin = lib.parent().map(|p| p.join("bin")).unwrap_or_default();
    // OUT_DIR is target\<profile>\build\lantern-movie-<hash>\out, or with newer versions of Cargo
    // target\<profile>\build\lantern-movie\<hash>\out.
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let Some(profile) = out.ancestors().find(|a| a.file_name().is_some_and(|n| n == "build")).and_then(Path::parent) else { return };
    // Cargo puts this folder on PATH for `cargo test` and `cargo run`, wherever it keeps the programs.
    println!("cargo:rustc-link-search=native={}", out.display());
    let Ok(entries) = std::fs::read_dir(&bin) else {
        println!("cargo:warning=no FFmpeg DLLs in {}; run scripts\\get-ffmpeg.ps1", bin.display());
        return;
    };
    // The LGPL wants its text to travel with the DLLs.
    if let Some(sdk) = lib.parent() {
        let _ = std::fs::copy(sdk.join("licenses/FFmpeg-LICENSE.txt"), profile.join("FFmpeg-LICENSE.txt"));
    }
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll")) {
            println!("cargo:rerun-if-changed={}", p.display());
            for dir in [out.clone(), profile.to_path_buf(), profile.join("deps"), profile.join("examples")] {
                copy_if_newer(&p, &dir);
            }
        }
    }
}

fn copy_if_newer(src: &Path, dir: &Path) {
    let dst = dir.join(src.file_name().expect("file name"));
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if modified(&dst).is_some() && modified(&dst) >= modified(src) {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    // A running lantern.exe holds the DLLs open; then the old copy stays, which is fine.
    let _ = std::fs::copy(src, &dst);
}
