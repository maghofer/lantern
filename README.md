<p align="center">
  <img src="assets/lantern-icon-256.png" width="128" alt="Lantern icon">
</p>

<h1 align="center">Lantern</h1>

<p align="center">
  A fast player and QC tool for film scans and video on Windows.
</p>

<p align="center">
  <img src="docs/images/compare.jpg" alt="Lantern showing a worn film scan on the left and its restored version on the right, split by a wipe line">
</p>

Lantern plays DPX and other image sequences, movies and discs, and helps you check them: scopes,
exact measuring, A/B compare, markers and a check for missing or damaged frames.

It is built for large scans on slow network storage. Double-click frame 10,234 of 20,000 and that
frame appears first, while the rest of the folder is still being listed. The window never waits for
a drive.

> **Status:** in active development. Settings and keys may still change.

## Download

Get the installer (`Lantern-….msi`) from the [releases page](https://github.com/maghofer/lantern/releases).
You need 64-bit Windows and a graphics card with DirectX 12. Lantern installs for your user account
only, without administrator rights, and lets you choose which file types open in it.

The installer is not signed yet, so Windows may show "Windows protected your PC". Click "More info",
then "Run anyway". Each release lists the checksums of its files.

Lantern looks for a newer version once, shortly after it starts, and tells you. "Update now" then
downloads the installer, checks it, installs it and starts Lantern again. You can switch the look at
the start off under Settings > Updates.

## Features

### Playback

- Starts playing at once, in realtime (dropping frames that would come too late) or showing every
  frame.
- Reads ahead into RAM. It can also keep copies of network files on a local SSD, so a shot you watch
  again plays from there.
- J/K/L shuttle up to 32×, in and out points, looping, and skipping over missing frames.
- Follows a scan while the scanner is still writing it.
- Missing and unreadable frames are shown as such, with the reason, and have their own colours in the
  timeline.
- Plays embedded sound, or a sound file attached to an image sequence, with an adjustable offset.

### Viewing and measuring

- Single channels, luma, exposure, invert and a deinterlace preview.
- `.cube` and `.3dl` LUTs, 1D and 3D. Lantern never applies a LUT by itself when it starts, so a look
  can't be mistaken for the scan.
- A pixel probe, and a marquee that measures size, position and aspect ratio in whole image pixels.
- Histogram, waveform (luma, RGB or parade) and vectorscope, for the whole frame or just the marquee,
  beside the picture or in a window of their own.
- Timecode, keycode and file metadata.
- Stills saved as PNG and copied to the clipboard.

![RGB parade and vectorscope beside the picture](docs/images/scopes.jpg)

### Compare

- Two sources by wipe, blend, difference, side by side or a quick toggle.
- Lined up by timecode when both have it. Drag B's handle in the timeline to shift B alone. Handy for a
  scan against its restoration, or a master against its viewing copy.

### Quality control

- Markers with colours and notes, with undo, exchanged with DaVinci Resolve as EDL or exported as CSV.
- A sequence check that finds missing frames, empty files and files of a different size. The full
  check also finds cut-off DPX files, format changes, and timecode and keycode jumps.

![The sequence check reports a missing and a cut-off frame, with markers beside it](docs/images/check.jpg)

<sub>The film scan in these pictures is computer-generated.</sub>

## Formats

| Kind | Supported |
|---|---|
| Image sequences and stills | DPX, OpenEXR (basic), TIFF, PNG, JPEG, WebP, Cintel raw (`.cri`, compressed) |
| Movies, through FFmpeg | MOV, MXF, MP4, MKV, AVI, MPEG, WebM and others, including ProRes, DNxHR, H.264 and H.265 |
| Sound | WAV, BWF, FLAC, AIFF, MP3, AAC, AC-3, DTS and others |
| Discs and cinema packages | DVD and Blu-ray folders and ISO images with their menus; DCP folders |

Lantern does not decrypt anything: copy-protected discs and encrypted DCPs are refused. Java menus on
Blu-ray discs don't work, but their titles can still be opened.

DPX support covers the 8, 10, 12 and 16-bit files that scanners and restoration tools commonly write.
Run-length encoded files and packed 10-bit files are not supported, and the orientation field is
ignored.

## Build

You need:

- 64-bit Windows and a graphics card with DirectX 12
- [Rust](https://rustup.rs) (stable, MSVC toolchain)
- Visual Studio Build Tools 2022 with the C++ tools

Download the FFmpeg files once, then build and start Lantern:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\get-ffmpeg.ps1
cargo run --release -p lantern-app
```

The script puts Lantern's own build of FFmpeg in `third_party\`: LGPL only, and just the parts Lantern
needs. It is made on GitHub by `scripts/build-ffmpeg.sh`, and its source is on the same release page.

To open something straight away, add a file or folder:

```powershell
cargo run --release -p lantern-app -- "D:\scans\reel1\scan.0010234.dpx"
```

No scans at hand? Make a test sequence with two missing frames:

```powershell
cargo run --release -p lantern-io --example gen_sequence -- testdata/generated/rgb10 --count 240 --skip 100,101
```

<details>
<summary>Build an installer</summary>

`scripts\get-wix.ps1` downloads the WiX toolset once. `scripts\build-installer.ps1` then builds a
per-user installer in `dist\`, which needs no administrator rights. GitHub builds the released
installers with the same scripts.

To offer updates inside your own network, pass a shared folder with `-UpdateDir` and publish to it
with `scripts\publish-release.ps1`. Lantern does not check a signature on installers it finds there,
so only use a folder you trust.

</details>

## Using Lantern

Drop a file or folder on the window, or press Ctrl+O. Opening another file hands it to the running
window; start with `--new-window` to get a second one.

To compare two sources, open both, select them in the playlist (Ctrl+click) and press Ctrl+B.

**Ctrl+K searches all functions** and runs one; F1 shows all keys. These are the most useful:

| Key | Action |
|---|---|
| Space | Play or pause |
| J / K / L | Shuttle backwards, stop, shuttle forwards |
| ← / → | One frame back or forward (with Shift: 10) |
| I / O | Set the in or out point (Ctrl+Shift+X clears both) |
| M | Add a marker (Shift+M edits it, Ctrl+Z takes the last change back) |
| ↑ / ↓ | Previous or next marker (with Shift: previous or next problem) |
| R / G / B / A / Y | Show one channel or luma (C: back to RGB) |
| + / - / 0 | Exposure up, down, reset |
| N | Negative (invert) |
| Backspace | Neutral picture: no exposure, channel, LUT or invert |
| F / 1 / 2 | Fit, 100%, 200% |
| U | LUT on or off |
| Ctrl+1 to Ctrl+5 | Scopes, markers, check, info, playlist |
| Ctrl+Shift+1 | Scopes in a window of their own |
| H | Hide or show all bars and panels |
| Ctrl+B | Compare mode |
| Ctrl+S | Save a still |

With the mouse: drag to draw a marquee, use the wheel to zoom, drag with the middle button to pan,
and drag with the right button to step through frames.

Settings are under Ctrl+, and in `%APPDATA%\Lantern\settings.toml`, which explains every option. All
keys can be changed there. If you are used to the keys of earlier versions, set the key map to "classic".

Lantern contains no telemetry. The only thing it looks up by itself is whether there is a newer version:
it asks GitHub once, a few seconds after the start, and shows a small note if there is one. You can turn
that off in the settings and use "Check now" there instead. Lantern never installs anything from the
internet by itself.

## Speed

Measured with real 4K scans. Your storage makes the biggest difference.

| | 10 GbE network share |
|---|---|
| First frame, 41–55 MB DPX | 135–225 ms |
| First frame, 19 MB mono DPX | 40–45 ms |
| Reading ahead | up to 481 MB/s, the limit of that server |

At that rate, 4K 12-bit mono plays at about 25 frames per second straight from the share. 4K RGB needs
about 1 GB/s, so it plays in realtime once it is in RAM or on a fast local drive.

## Known limits

- Windows only.
- Sound is silent when playing backwards or shuttling.
- No subtitles in DCPs, no OpenColorIO, and only the first part of multi-part EXR files.
- Cintel raw colours have not yet been compared with DaVinci Resolve.

[docs/HANDOFF.md](docs/HANDOFF.md) has the full list, along with the design decisions, architecture and
measurements.

## Contributing

Bug reports are welcome. For a file that won't open, please say which device or program wrote it. Only
attach samples you are allowed to share.

For code changes, please run these first:

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
```

The code is a Cargo workspace with one crate per job. `lantern-app` is the program, `lantern-media` ties
readers and caches together, and `lantern-render` does the work on the graphics card.

## Licence

Lantern is licensed under either the [MIT licence](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
Lantern by you, as defined in the Apache-2.0 licence, shall be dual licensed as above, without any
additional terms or conditions.

Movies are decoded by [FFmpeg](https://ffmpeg.org), a separate project under the LGPL 2.1 or later. Its
DLLs are separate files that you may replace, and their source is offered with every release. The Rust
packages Lantern uses keep their own licences. The installer puts all licence texts in the `licenses`
folder next to the program. The icon and backdrop picture were made with an AI tool.

Product names belong to their owners and are used only to describe compatibility.
