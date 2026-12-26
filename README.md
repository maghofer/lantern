<div align="left">

<img src="assets/lantern-icon-256.png" width="96" alt="Lantern icon">

<h1>Lantern</h1>

[![Latest release](https://img.shields.io/github/v/release/maghofer/lantern?style=flat-square)](https://github.com/maghofer/lantern/releases/latest)
[![MIT OR Apache-2.0 licensed](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-brightgreen.svg?style=flat-square)](#license)
[![CI](https://github.com/maghofer/lantern/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/maghofer/lantern/actions/workflows/ci.yml?query=branch%3Amain)

</div>

Lantern is a fast player for image sequences, video and discs on Windows, written in Rust with egui
and wgpu. It is made for people who have to check what they play: it has scopes, a pixel probe, A/B
compare, markers and a check for missing or damaged frames. Large files on slow network storage are
the normal case, so the frame you open appears first, while the rest of the folder is still being
listed.

![Big Buck Bunny in Lantern: the original and a graded copy, split by a wipe line](docs/images/compare.jpg)

Lantern is in active development. Settings and keys may still change.

## Requirements

- 64-bit Windows
- A graphics card with DirectX 12

## Installation

Download `Lantern-<version>.msi` from the
[latest release](https://github.com/maghofer/lantern/releases/latest) and open it. It installs for
your user account, needs no administrator rights and lets you choose which file types open in Lantern.

The installer has no Windows certificate yet, so Windows may show "Windows protected your PC". Click
"More info", then "Run anyway". `SHA256SUMS.txt` in the release has the checksums.

To install without any dialogs:

```powershell
msiexec /i Lantern-<version>.msi /qn
```

Lantern asks GitHub for a newer version once, a few seconds after it starts. It downloads and
installs one only when you click "Update now", and only if it is signed with the key of Lantern's
releases. There is no telemetry.

## Configuration

Lantern works without any setup. `Ctrl+,` opens the settings. They are kept in
`%APPDATA%\Lantern\settings.toml`, which explains every option. These are worth knowing early:

| Setting | What it does | Default |
|---|---|---|
| `path` in `[ssd_cache]` | Folder on a local SSD for copies of frames from network drives, so a shot you watch again plays from there | off |
| `ram_mb` in `[cache]` | RAM for reading ahead, in MB | `0`: half of your RAM |
| `folder` in `[lut]` | Folder with the LUTs to list in the LUT menu | none |
| `check` in `[update]` | Look for a newer version at the start | `true` |

## Quick start

1. Drop a file or folder on the window, or press Ctrl+O. One frame is enough to open its whole
   sequence.
2. Press Space to play, or J, K and L to shuttle.
3. Press Ctrl+K and type what you want to do. The search covers every function and shows its key.

To compare two versions, open both, select them in the playlist with Ctrl+click and press Ctrl+B.

## What it does

- **Playback:** in realtime or showing every frame, with shuttle up to 32×, in and out points, and
  sound from the movie or from a file you attach. Lantern can follow a sequence or MXF file while it is
  still being written.
- **Viewing:** single channels, exposure, invert, a deinterlace preview, and `.cube` and `.3dl` LUTs.
  A LUT is never applied by itself at the start, so a look can't be mistaken for the material.
- **Measuring:** histogram, waveform and vectorscope for the whole frame or a selected area, a pixel
  probe, and a marquee that gives size, position and aspect ratio in image pixels.
- **Compare:** wipe, blend, difference, side by side or a quick toggle. Two sources with timecode are
  lined up by it, and you can shift one against the other in the timeline.
- **Checking:** finds missing frames, empty files and files of a different size. The full check also
  reads DPX headers and finds cut-off files, format changes, and timecode and keycode jumps.
- **Markers:** with colors, notes and undo. They can be exchanged with DaVinci Resolve as EDL and
  exported as CSV.

![RGB parade and vectorscope beside the picture](docs/images/scopes.jpg)

![The check panel lists a missing and a cut-off frame, with markers beside it](docs/images/check.jpg)

<sub>The pictures show <a href="https://peach.blender.org/"><em>Big Buck Bunny</em></a>, © 2008 Blender Foundation,
www.bigbuckbunny.org, <a href="https://creativecommons.org/licenses/by/3.0/">CC BY 3.0</a>. Some were changed to show
Lantern's functions.</sub>

On a 10 GbE network share, the first frame of a 41 to 55 MB DPX file appeared after 135 to 225 ms, measured
on a workstation with a 24-core CPU and an RTX 4090.

## Supported formats

| Kind | Formats |
|---|---|
| Images and sequences | DPX, OpenEXR, TIFF, PNG, JPEG, WebP, compressed Cintel raw (`.cri`) |
| Video, through FFmpeg | MOV, MXF, MP4, MKV, AVI, MPEG, WebM and others, including ProRes, DNxHR, H.264 and H.265 |
| Sound | WAV, BWF, FLAC, AIFF, MP3, AAC, AC-3, DTS and others |
| Discs and cinema packages | DVD and Blu-ray folders and ISO images with their menus, DCP folders |

What does not work:

- Copy-protected discs and encrypted DCPs. Lantern does not decrypt anything.
- Java menus on Blu-ray discs, and subtitles in DCPs.
- DPX files that are run-length encoded or packed 10-bit. The orientation field is ignored.
- Multi-part EXR files, beyond their first part.
- OpenColorIO.
- Sound while playing backwards or shuttling.

The colors of Cintel raw files have not yet been compared with DaVinci Resolve.

## Keys and mouse

F1 shows all keys, and you can change each of them in the settings.

| Key | Action |
|---|---|
| Space | Play or pause |
| J / K / L | Shuttle backwards, stop, shuttle forwards |
| ← / → | One frame back or forward, with Shift 10 frames |
| I / O | Set the in or out point |
| M | Add a marker |
| ↑ / ↓ | Previous or next marker, with Shift previous or next problem |
| R / G / B / A / Y | Show one channel or luma, C goes back to RGB |
| + / - / 0 | Exposure up, down, reset |
| F / 1 / 2 | Fit, 100%, 200% |
| Backspace | Neutral picture, without exposure, channel, LUT or invert |
| Ctrl+1 to Ctrl+5 | Scopes, markers, check, info, playlist |
| Ctrl+S | Save a still |

Drag to draw a marquee, turn the wheel to zoom, drag with the middle button to pan, and drag with the
right button to step through frames.

## Building from source

You need [Rust](https://rustup.rs) 1.95 or newer with the MSVC toolchain, and the Visual Studio 2022
Build Tools with the C++ tools. Fetch Lantern's own LGPL build of FFmpeg once, then build and start
Lantern:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\get-ffmpeg.ps1
cargo run --release -p lantern-app
```

This makes a test sequence with two missing frames, about 600 MB in size:

```powershell
cargo run --release -p lantern-io --example gen_sequence -- testdata/generated/demo --count 48 --size 2048x1556 --skip 20,21
```

`scripts\get-wix.ps1` and then `scripts\build-installer.ps1` build an installer in `dist\`.

## Testing

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
```

The tests for the graphics card are skipped on a computer without one.

## Contributing

Bug reports are welcome in the [issues](https://github.com/maghofer/lantern/issues). For a file that
won't open, please say which device or program wrote it, and only attach samples you are allowed to
share. Please run the two commands above before you send a code change.

## License

Lantern is licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
Lantern by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.

Video is decoded by [FFmpeg](https://ffmpeg.org), a separate project under the LGPL 2.1 or later. Its
DLLs are separate files that you may replace, and their source is part of every release. The installer
puts the license texts of FFmpeg and of the Rust packages in the `licenses` folder next to the program.
The icon and the backdrop picture were made with an AI tool.

Product names belong to their owners and are used only to describe compatibility.
