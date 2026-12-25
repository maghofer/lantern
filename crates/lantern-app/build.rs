//! Delay-load the FFmpeg DLLs: they load when the first movie is opened, so starting Lantern on
//! a DPX (or anything that isn't a movie) never pays for them. The DLL names come from the SDK's
//! `.def` files (`avcodec-62.def` -> `avcodec-62.dll`).

/// Version information in the exe (Explorer's Details tab) and, when `assets/lantern.ico` exists, its icon.
fn embed_resources() {
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|o| o != "windows") {
        return;
    }
    let ico = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/lantern.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    let mut res = winresource::WindowsResource::new();
    res.set("FileDescription", "Lantern: image sequence and movie player, QC tool");
    res.set("ProductName", "Lantern");
    res.set("InternalName", "lantern");
    res.set("OriginalFilename", "lantern.exe");
    if ico.exists() {
        res.set_icon(&ico.to_string_lossy());
    }
    if let Err(e) = res.compile() {
        // A missing resource compiler must not stop a build that only wants to run the app.
        println!("cargo:warning=could not embed version information: {e}");
    }
}

fn main() {
    embed_resources();
    println!("cargo:rerun-if-env-changed=FFMPEG_DLL_PATH");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc");
    if msvc {
        // Only updates use these, seconds after the start.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winhttp.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:bcrypt.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    let Some(lib) = std::env::var_os("FFMPEG_DLL_PATH").filter(|_| msvc) else { return };
    let Ok(entries) = std::fs::read_dir(&lib) else { return };
    let mut any = false;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("def"))
            && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
        {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{stem}.dll");
            any = true;
        }
    }
    if any {
        // Delay-loaded DLLs that nothing imports are fine; don't warn about them.
        println!("cargo:rustc-link-arg-bins=/IGNORE:4199");
    }
}
