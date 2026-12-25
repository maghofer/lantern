# Lantern

Fast Windows image-sequence player and QC tool for DPX film scans (Rust + wgpu + egui).

**Read `../HANDOFF.md` first, if it is there.** It lies next to the clone, not in this public
repository: keep it out. It holds the goals, decisions, architecture, measurements, known gaps and
open questions. Add to it only decisions, measurements, gaps and open questions, not descriptions of
features (the code has those).

- First time on a machine: `powershell -ExecutionPolicy Bypass -File scripts\get-ffmpeg.ps1`
  (Lantern's own LGPL build of FFmpeg into `third_party\`, git-ignored; `lantern-movie` needs it to build)
- Build and run: `cargo run --release -p lantern-app -- <path to a frame>`
- Probe movies: `cargo run --release -p lantern-movie --example movie_info -- <file or folder>`
- Check before committing: `cargo test --workspace` and `cargo clippy --workspace --all-targets` (keep it warning-free)
- Benchmark loading: `cargo run --release -p lantern-media --example open_bench -- <frame> [--threads N] [--jump F]`
  (use frames not read before; Windows caches file data)
- Synthetic test data: `cargo run --release -p lantern-io --example gen_sequence -- testdata/generated/<name> ...`;
  tagged colour-bar movies: `powershell -ExecutionPolicy Bypass -File scripts\gen-bars.ps1`
- Top priority is speed and a UI thread that never blocks on I/O. Prefer real-scan measurements to guesses.
