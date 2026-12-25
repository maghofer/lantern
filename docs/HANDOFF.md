# Lantern: handoff

Context for whoever (usually Claude) continues Lantern: goals, decisions, architecture, measurements,
open points. What a feature does is in the code and its tests. Add here only what those cannot tell:
a decision and its reason, a measurement, a gap, an open question.

Status (2026-11-24): done are playback and I/O, QC core, formats, compare and scopes, settings,
markers, integrity check, installer, plus discs (DVD, Blu-ray, DCP), Cintel raw, scans in progress,
sound files, invert, deinterlace preview, fixed playback rate and J/K/L shuttle.

---

## 1. What Lantern is

A fast image-sequence and video player and QC tool for **Windows**, inspired by Video Village's
*Screen* and made for film archive work. Keep licensing clean: permissive dependencies, LGPL FFmpeg
only, no GPL.

- **~90% of the material is DPX film scans**, often overscanned (perfs and gate visible), typically
  4K, 10- or 12-bit, RGB, RGBA or mono. Media often lives on **slow SMB shares**.
- **Speed is the top priority:** open as fast as possible, even from a share; double-clicking frame
  10 234 of 20 000 shows **that frame** first, before the folder is listed; the **UI thread never
  blocks** on I/O. Realtime 4K DPX over a slow share is impossible, so read ahead and cache smartly.
- How the maintainer works: plan and ask before big steps; real-world measurements over guesses;
  keep the architecture modular.

## 2. Decisions

| Topic | Decision |
|---|---|
| Stack | Rust + wgpu + egui (eframe) |
| Formats | DPX (primary), EXR, TIFF/PNG/JPEG, Cintel raw, all common movies via FFmpeg (LGPL 8.1 DLLs, delay-loaded), discs and DCPs |
| Colour | Own pipeline applying a LUT (.cube/.3dl, 1D + 3D, in the shader); OCIO only ever as an optional backend baking into the same LUT textures |
| FFmpeg | Our own build of an official release (`scripts/build-ffmpeg.sh`, made by GitHub, kept in a release `ffmpeg-<version>` with its complete source). Ready-made builds link some 50 more libraries into the DLLs, all of whose sources and notices would have to go with a public installer. Only dav1d (AV1) and zlib are linked in. Lost with the change: formats only outside libraries read (JPEG XL, AVS3, tracker music). Decoding speed against the ready-made build (synthetic 4K movies, 2026-12-24): equal for ProRes, DNxHR, H.264, HEVC and AV1, about 5% slower for JPEG 2000 (older compiler) |
| Public installer | Built by GitHub from a tag, never on a PC (whose paths would end up in the exe), without an update folder. A release starts as a draft; a person publishes it. Not signed for now |
| Update check | GitHub is asked once, 5 s after the start, and by "Check now" in the settings; `update.check = false` turns the first off. The request goes through WinHTTP (delay-loaded), so no TLS packages. Releases count by their tag `v<version>`; those of FFmpeg are in the same list |
| Update in place | "Update now" downloads `Lantern-<version>.msi` of that release, compares it with the size and SHA-256 in GitHub's list of releases, and installs it; without a checksum there, or if Lantern was not installed by the installer (`InstallFolder` in `HKCU\Software\Lantern`), only the download page is offered. Checksum and file both come from GitHub over HTTPS: that catches a damaged or swapped file, not someone who can publish releases of this repository. Only a signing certificate (or an own signing key) would. A copy of lantern.exe in `%TEMP%` does the install (`install.rs`), not PowerShell, which can be blocked or slow |
| C runtime | Linked into lantern.exe (`.cargo/config.toml`): `vcruntime140.dll` is not part of Windows, and the installer does not bring it |
| Cache | RAM + local SSD tier (raw file bytes, keyed by path + size + mtime) |
| Instances | Single instance: a second launch hands the path over a named pipe (~5–15 ms); `--new-window` opts out |
| Playback | Play always starts at once. "Show all frames" off (default): realtime, dropping frames; on: every frame, waiting on late ones |
| Not remembered between runs (by decision) | Sound offset, View > Invert, Deinterlace (off at every start), fixed playback rate (every file opens at its own rate) |
| LUT at start | Never applied at start, whatever `[startup] restore` says: a look nobody chose could be taken for the scan. The LUT menu lists up to 8 recent LUTs; one whose file is gone drops out |
| UI text glyphs | egui's own fonts only (Ubuntu Light, Hack as its fallback for arrows and triangles; the emoji fonts, behind `monochrome_emoji_fonts` since 0.37, stay off). A test (`theme.rs`) fails on any character in the code they lack: draw the symbol or pick another |
| Viewer mouse | Left drag draws the marquee (Shift: preset aspect; on an edge: resizes), Ctrl+drag moves it, middle drag pans, right drag steps frames (left back, right forward), right click plays / pauses. Replaced Ctrl+drag draw / Alt+drag move / plain drag pan |
| Playlist | Its own file, `playlist.toml` (it can hold thousands of items), restored whatever `[startup] restore` says: it is the user's content, not a setting. In single window mode everything opened from outside (Explorer, command line, Open dialog, a drop on the viewer) goes on it; files dropped on the panel are only added. A folder adds its movies, sequences (2+ files) and discs, not single images or sound files. Only the A side remembers its playhead |
| Viewer drops and selection | A drop on the viewer acts like one on the panel: a single file opens as before; several files open the first; folders are walked and the first find opens (the sequence with the most frames in the first batch), unless something else was opened meanwhile. The panel shows itself once a drop gives 2+ items. The list selects like a file list (click, Ctrl, Shift, Ctrl+Shift; double-click or Enter opens; Delete removes); Alt+click compares A with an item |
| Compare mode (Ctrl+B) | One switch, shown once the playlist has 2 items and usable with exactly 2 selected (A stays A if it is one of them). Its options live in a bar under the top bar (icons for the existing modes only). B's manual move/scale and the offset field are gone: B is fitted (or placed by the marquee) and the offset is set by dragging B's handle on the timeline (the orange "B" under A's), which always moves B alone, linked or not; Shift drags frame by frame, double click or "Line up" goes back to +0, and the distance is written beside the handle. Before, B's playhead was a thin line that moved alone only when unlinked, and nobody found it. A click on B's row still goes to that frame (both when linked). Side by side, each pane has its own zoom/pan; "Link view" (default on) makes zoom/pan act on both by the same amount, keeping any difference set while unlinked. The mode last used (wipe, side by side, ...) comes back with the next B, also after a restart. Linking state is not saved |
| Panels (confirmed in use) | A rail at the right edge names every panel. Scopes and markers are docked beside the picture (stacked when both are open, at most half the width). Check, info, playlist and disc go over the picture's edge, one at a time, away while playing unless pinned, back on pause. The scopes can have a window of their own (`dock.rs`) |
| Key map (proposal, to be confirmed in use) | `[app] keymap`: "lantern" (default) or "classic" (the keys up to 0.3.5); `[keys]` goes on top of either. Functions added since and whose key is taken in Classic have none there, and are in the search (Ctrl+K). Shift+digit is looked up by the physical key as well, since it arrives as a symbol that differs by layout |
| Marker undo | Snapshots of the whole marker list before each change (100 steps, typing in one marker is one step), per open media, not kept between runs |
| Everything hidden (H) | Not remembered. Adding a marker only sets it and leaves the picture alone; warnings still show in the corner |
| Settings | `settings.toml` is the user's; Lantern edits it only through the settings window, in place, comments kept. What Lantern remembers itself goes to `state.toml` |
| Frame numbers | A name without a leading zero does not say how its sequence is padded, so `SeqPattern` learns it from the folder's names; until then a frame is tried under both names. Missing frames are `lantern_core::Gaps` (runs): never list them one by one. Up to 4096 files whose numbers span a million or more, at least 1000 apart on average, are separate pictures (named by date and time), not a sequence; the thresholds are a guess |
| Damaged files | They fail their own frame only: the loader catches panics in decoders, and image readers take memory through `pixel_bytes` and `zeroed` (sides up to 65,536, pixels up to 4 GB) |

## 3. Working on it

- Toolchain: rustup stable (MSVC) and VS 2022 Build Tools (VCTools). FFmpeg SDK once:
  `scripts\get-ffmpeg.ps1`. Check before committing: `cargo test --workspace`,
  `cargo clippy --workspace --all-targets` (warning-free).
- **Test data is not in git.** `lantern-io --example gen_sequence -- <out_dir> [--count N] [--size WxH]
  [--bits 10|12|16] [--packed] [--mono] [--alpha] [--le] [--skip 5,17] [--format dpx|tif|png|jpg|exr|…]`
  into `testdata/generated/`; tagged colour bars: `scripts\gen-bars.ps1`; sound files:
  `scripts\gen-sound.ps1`. The measurements below also used real scans
  and movies, which are not public.
- **Benchmarks** (headless, lantern-media examples unless noted): `open_bench` (first frame, scan,
  throughput, jump), `play_bench` (playback through the real policy, counts stalls), `compare_bench`
  (A and B loading at once); `lantern-io --example decode_bench`, `read_bench`; `lantern-render`
  examples `unpack_bench`, `lut_shader_bench`, `scope_bench`; `lantern-lut --example lut_bench`;
  `lantern-media --example waveform_bench`; `lantern-movie --example movie_info`, `growing_mxf`.
  **Windows caches file data: always benchmark on frames not read before.**
- **Env vars:** `LANTERN_TRACE=1` (start-up timings, wgpu/egui warnings), `LANTERN_CACHE_MB` (default
  half of RAM, at most RAM − 4 GB), `LANTERN_IO_THREADS` (default 4), `WGPU_BACKEND` (default dx12).
- **Settings and state:** `%APPDATA%\Lantern\settings.toml` (template written on first start, unknown
  keys are errors, a broken file falls back to defaults with a warning) and `state.toml`. To test
  without touching the user's files, start Lantern with `APPDATA` pointing to a scratch folder.
- **Public releases:** raise `version` in `Cargo.toml`, commit, push a tag `v<version>`. GitHub
  (`.github/workflows/ci.yml`) tests, builds and tries the installer, and makes a draft release with
  it, the FFmpeg source and checksums; publish the draft by hand. Every push builds an installer too
  (attached to the run). Another FFmpeg: see the top of `scripts/build-ffmpeg.sh`.
- **In-house installer and releases:** `scripts\get-wix.ps1` once, `scripts\build-installer.ps1` builds
  `dist\Lantern-<version>.msi` (per user, file types and Explorer entries). To release: raise
  `version` in `Cargo.toml`, commit, build the installer, then
  `scripts\publish-release.ps1 -Dir <folder> -Notes "…"` (copies the MSI to that release folder,
  replaces `latest.toml`). Such a build checks `latest.toml` in that folder instead of GitHub, on a
  detached low-priority thread 5 s after start and every 4 h, silently on any failure; the
  folder is built in with `build-installer.ps1 -UpdateDir <folder>` (`LANTERN_UPDATE_DIR`). The MSI found there is not signature-checked, so use only a trusted folder.

## 4. Architecture

Cargo workspace, one crate per concern, **dependencies only point downward**:

```
lantern-app ──► lantern-media ──► lantern-cache ──► lantern-core
    │              ├────────► lantern-disc ───► lantern-core      (DVD, Blu-ray, ISO, DCP)
    │              ├────────► lantern-io ─────► lantern-core
    │              ├────────► lantern-movie ──► lantern-core      (FFmpeg, the only crate with it)
    │              ├────────► lantern-audio                       (WASAPI output, clock)
    │              ├────────► lantern-seq
    │              └────────► lantern-diskcache
    ├──────► lantern-audio
    └──────► lantern-render ──► lantern-core
                   └────────► lantern-lut
```

| Crate | Job |
|---|---|
| `lantern-core` | Types only: `PixelLayout` (with `sample()`, the **CPU reference unpack**), `RawImage`, `Timecode`, `Metadata`, `buffers` (pooled frame buffers) |
| `lantern-seq` | Sequence patterns, folder scan (`FindFirstFileExW`, server-side wildcard), `DirWatch`, `stat_fresh` |
| `lantern-io` | Image readers (DPX left packed for the GPU; TIFF, PNG, JPEG, WebP, EXR, Cintel raw decoded); format from magic bytes |
| `lantern-cache` | `Loader` (threads, RAM cache with byte budget, read stride), `FrameSource`, `schedule` (pure) |
| `lantern-diskcache` | SSD tier (`.lcf` per source file, LRU cap, verified trailer) |
| `lantern-check` | Sequence integrity check, no UI |
| `lantern-media` | `Session` (never blocks), movies (`MovieSource`, decoder pool), `playback.rs` (pure policy), audio tracks, `compare.rs` (B), live watching, sound-file sessions, waveform peaks |
| `lantern-audio` | WASAPI output on its own threads; never blocks the caller |
| `lantern-lut` | `.cube`/`.3dl` parsing, `Lut::apply` (**CPU reference**) |
| `lantern-movie` | FFmpeg: probe, `MovieDecoder` (native planes, runs for long-GOP, D3D11VA), `AudioDecoder`, growing MXF |
| `lantern-render` | `unpack.wgsl`, display and LUT shaders, compare, scopes, deinterlace; CPU twins of each |
| `lantern-disc` | UDF/ISO reader, DVD and HDMV navigation, DCP; CSS/AACS and KDM-encrypted refused |
| `lantern-app` | The UI binary; keys in `keymap.rs` (all overridable in `[keys]`; F1 lists them) |

**Instant open.** `main()` opens the session before eframe creates the window, so the first read
overlaps window and GPU start-up. Parsing the path needs no I/O. While the playhead frame is not
cached (after open and after every jump, not while playing) only that frame is read. The folder is
listed in batches of 1024 with an optimistic extent meanwhile. Then the cache window fills 3/4 ahead,
1/4 behind; eviction drops the farthest frame (behind counts 3×). Opening a folder lists it on a
background thread for its longest sequence; after 250 ms the first image found is shown meanwhile;
a newer open replaces a pending one.

**Cancellation.** Loader threads check between 4 MB chunks whether their frame is still wanted.

**GPU pipeline.** File bytes go to a storage buffer; `unpack.wgsl` expands them to an `rgba32float`
texture (`rgba16float` without `FLOAT32_FILTERABLE`). **Three entry points** (`main_int`,
`main_float`, `main_planar`), one pipeline each: a single one took ~1 s to build on DX12. Only
`main_int` is built at start (~25 ms); keep new paths out of it and check `LANTERN_TRACE`'s
"unpack pipeline … built in" after shader changes. Display: exposure → LUT or view curve → channel
view. **CPU references and shaders must stay in sync**; `lantern-render/tests/gpu_*.rs` enforce it
(skipped without a GPU).

**Playback.** Realtime: the clock picks the frame, the newest arrived one is shown, the loader reads
every k-th frame (k from the measured read rate), every frame while ≥ 1 s is buffered. Realtime
shows at most 60 pictures a second (`MAX_SHOWN_FPS`), so fast clocks (shuttle up to 32×) read every
k-th frame. Sound is the clock when present, off while the play rate differs from the file's.

## 5. Measurements

**Machine A** (RTX 5070 Ti, NVMe, 2.5 GbE): cold start ~650–700 ms to first frame, of which DX12 adapter
enumeration is 250–300 ms (single instance is the real fix). NVMe 6.8 GB/s. SMB ~220–265 MB/s; one
read thread already fills the link, 16–32 threads were slightly worse.

**Machine B** (24-core CPU, 128 GB, RTX 4090, 10 GbE share):

| | Network share |
|---|---|
| Folder scan (160 files) | 1–46 ms |
| First frame | 135–225 ms (41–55 MB DPX); 40–45 ms (19 MB mono) |
| Throughput 1 / 2 / 4 / 8 threads | 261 / 400 / **481** / 458 MB/s |
| Jump while reading ahead | 236–332 ms |

- Cold reads top out at ~470 MB/s, the same as an unbuffered robocopy: the server's storage is the
  ceiling, not our read path (cached frames copied at 885 MB/s). 25 fps 4K RGB needs 1.04 GB/s, so
  ~11 fps cold; **4K mono 12-bit just about plays in realtime**.
- A single stream is ~260–300 MB/s: splitting the playhead frame into parallel range reads could cut
  first-frame time towards ~90 ms (not done).
- Local RAID: 18 477-file folder with 69 gaps scanned in 7 ms; reads 11–17 GB/s.
- Local drives use unbuffered overlapped reads (2–3× faster on NVMe); network drives stay buffered
  (as fast or faster on SMB), so they cancel only between 4 MB chunks.
- Frame buffer pool: HEVC Main 10 102 → 124 fps, H.264 175 → 184; a CPU write into new memory costs
  3.6 ms per 12 MB against 0.4 ms reused.
- Reading ahead while playing (instead of only the playhead frame): 4K DPX 109 → 219 fps.
- Intra-codec movies once leaked a CPU decoder per frame (171 GB in 3 min); now ≤ 16 idle decoders,
  flat ~9.4 GB (`intra_movie_keeps_one_decoder_per_thread`). Watch private bytes when touching decoders.
- Own file dialog listing (cold): 73 635 frames 1.8 s (first rows 21 ms); folders on a slow share 2.5–7 s
  (server latency). Opening from the dialog lists the folder a second time (handing it over is a
  possible saving).
- Waveform low-pass (RTX 4090, 4096×3112, `scope_bench`): R G B parade 0.32 ms, filtered 0.45 ms
  (half-width = frame width / 512, so 8 px at 4K: 17 reads per pixel).
- JPEG 2000 DCP from the share ~110 fps (4 threads); Cintel raw 4096×3072 ~29 ms per frame
  (4 threads); a 837 MB 96 kHz WAV's peaks read in 1.8 s from the share.

## 6. Real-world formats and findings

- **DPX:** real ARRISCAN XT and DIAMANT files are **12-bit packing 0** (tight bit stream, LSB-first
  within each 32-bit word; matched FFmpeg on 100% of ~2 M samples) and 10-bit method A (BE and LE).
  Crops are fixtures in `lantern-io/tests/fixtures`. ARRISCAN writes 0 instead of "undefined" into
  unused fields and ASCII zeros as keycode (both hidden); its RGBA alpha (~256–511) is probably the
  infrared dirt channel. TC frame count = file frame number on both.
- **Cintel raw:** colour matrix read from key 109 column by column is a **deduction, not yet
  compared with Resolve's decode**; key 112 unexplained; key 120 maybe white-balance gains.
  Uncompressed CRI refused until a real file confirms the bit order.
- **Growing MXF (ARRISCAN XT):** ProRes HQ padded to a constant frame size; FFmpeg trusts header
  durations (a cut-short copy reported all frames, zero durations gave none), so Lantern counts whole
  frames itself and hands FFmpeg a trimmed view. VBE essence cannot be followed.
- **Scans in progress:** the storage is never listed again (directory change notifications plus a
  look-up of the next frame by name); a frame counts once complete (a later frame appeared, or 1.5 s
  unchanged), so half-written files are never read.

## 7. Known gaps and unverified points

- **Not yet seen live:** a real MXF or folder while the ARRISCAN or ScanStation writes it (header
  mid-recording, whether ScanStation MXFs are CBE, whether ARRI storage sends change notifications).
  Without notifications only new frames at the end are found.
- Filled 12-bit and 10-bit method B DPX checked against the spec only; packed 10-bit refused; only
  image element 0, no RLE, **orientation ignored**.
- A 20 000-file folder *on the share*, cold start on other workstations, hardware decode on an
  integrated GPU: untested.
- Movies: no SSD tier; long-GOP frame numbers assume constant frame rate; hardware decode copies
  frames back (no zero-copy).
- Sound: display latency not compensated; output stays on the device Lantern started with; MXF with
  one mono stream per channel plays one stream; reverse and shuttle are silent.
- No mipmaps (aliasing on grain when zoomed far out).
- The pixel probe (bottom bar) shows only 0-1 or shown values: code values and the old viewer
  readout are gone (marquee statistics still give codes).
- Playlist lengths: a sequence's rate comes only from its first DPX header; other formats are timed at 24 fps (marked `~`) until opened. Movie lengths are FFmpeg's header (3 threads); untested on a big folder on a share. During an Explorer drag the window gets no pointer moves (winit 0.30), so the drop target is found with `GetCursorPos`; untested with mixed-DPI monitors. Saved lengths are not checked against changed files until the item is opened.
- The waveform low-pass width (frame width / 512 each side) is a guess, not matched to Resolve's.
- UI reads loader state through a short-held mutex; `Loader::cached_frames()` copies lists each UI
  frame and eviction is O(n): fine so far, revisit for very large caches.
- A small race: an old session's scan thread may call `set_extent` once after a new one opens.
- Not done: DCP subtitles, `.srt` sidecars, temporal deinterlacing and bob playback, Explorer file
  types for sound files, dB waveform scale, OCIO, multi-part EXR choice, content-area auto-detection
  for the marquee. Deferred: collaboration, PDF report, drawings, licence checks. Ideas: framing guides and safe areas, thumbnail strip, a `lantern-probe` CLI for batch QC.

## 8. Open questions

1. Which *Screen* behaviours and hotkeys users rely on.
2. Where notes should live (next to the media, a shared folder, a database later).
3. Typical workstation RAM and GPU beyond the one measured.

## 9. Conventions

- Measure before and after performance changes (`open_bench`, `LANTERN_TRACE`), on unread frames.
- Keep CPU references and shaders in sync (the GPU tests guard it).
- WGSL: `layout` is a reserved word. DX12 compiles with FXC: no vector indexing with a loop variable
  inside loops, and set `zero_initialize_workgroup_memory: false` for shaders with large workgroup
  arrays they clear themselves (83 s → 150 ms for the histogram). Run GPU tests with
  `WGPU_BACKEND=dx12` too; tests pick Vulkan by default.
- egui 0.37 / wgpu 30 differ from older examples online (`App::ui(&mut self, ui, frame)`,
  `egui::Panel::top(..).show(ui, ..)`, `request_adapter` returns a `Result`); read the sources in
  `~/.cargo/registry/src` when unsure.
- New format → a module in `lantern-io` and one arm in `decode_keep_file` (plus its extension);
  decoded formats hand the file bytes back so the SSD tier can still store them.
