# Movie fixtures

Tiny clips made with a full LGPL build of FFmpeg 8.1, so no GPL encoder was involved. `F` is its
`ffmpeg.exe` (not the smaller one from `scripts/get-ffmpeg.ps1`, which lacks some of these encoders).

```bash
$F -f lavfi -i "testsrc2=size=64x36:rate=25:duration=0.2" -f lavfi -i "sine=frequency=1000:sample_rate=48000:duration=0.2" \
   -c:v prores_ks -profile:v 3 -pix_fmt yuv422p10le -c:a pcm_s24le -timecode 01:00:00:00 \
   -metadata:s:v:0 reel_name=A001 -color_primaries bt709 -color_trc bt709 -colorspace bt709 prores_hq.mov
$F -f lavfi -i "testsrc2=size=64x36:rate=25:duration=0.2" -c:v prores_ks -profile:v 4 -pix_fmt yuva444p10le prores_4444.mov
$F -f lavfi -i "testsrc2=size=256x144:rate=24000/1001:duration=0.2" -c:v dnxhd -profile:v dnxhr_hq -pix_fmt yuv422p \
   -timecode 10:00:00:00 dnxhr_hq.mxf
$F -f lavfi -i "testsrc2=size=128x72:rate=25:duration=0.4" -c:v h264_mf -pix_fmt nv12 h264.mp4
# hevc_mf fails at these sizes on the machine used; NVENC is part of the LGPL build.
$F -f lavfi -i "testsrc2=size=256x144:rate=25:duration=0.4" -c:v hevc_nvenc -pix_fmt p010le hevc.mp4
# Long-GOP with B-frames: 60 frames each.
$F -f lavfi -i "testsrc2=size=256x144:rate=25:duration=2.4" -c:v h264_nvenc -g 12 -bf 2 -pix_fmt yuv420p h264_gop12_bf2.mp4
$F -f lavfi -i "testsrc2=size=256x144:rate=25:duration=2.4" -c:v hevc_nvenc -g 16 -bf 2 -pix_fmt p010le hevc10_gop16.mkv
$F -f lavfi -i "testsrc2=size=256x144:rate=25:duration=2.4" -c:v mpeg2video -g 15 -bf 2 -b:v 1M mpeg2_gop15.ts
# Sound: a BWF with a time reference of 10:00:00:00, and a plain mono WAV at 44.1 kHz.
$F -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" -f lavfi -i "sine=frequency=880:sample_rate=48000:duration=1" \
   -filter_complex "[0][1]join=inputs=2:channel_layout=stereo" -c:a pcm_s16le -write_bext 1 -metadata time_reference=1728000000 bwf_48k_stereo.wav
$F -f lavfi -i "sine=frequency=1000:sample_rate=44100:duration=0.5" -c:a pcm_s16le mono_44k1.wav
# Pixel formats that are not planar as decoded (2026-11-17): uncompressed 2vuy, QuickTime Animation
# (packed RGB, converted by swscale), grey.
$F -f lavfi -i "testsrc2=size=64x36:rate=25:duration=0.2" -c:v rawvideo -pix_fmt uyvy422 -tag:v 2vuy uyvy422.mov
$F -f lavfi -i "testsrc2=size=64x36:rate=25:duration=0.2" -c:v qtrle -pix_fmt rgb24 qtrle_rgb24.mov
$F -f lavfi -i "testsrc2=size=64x36:rate=25:duration=0.2" -c:v ffv1 -pix_fmt gray10le ffv1_gray10.mkv
```

The JPEG 2000 encoder cannot write DCI X'Y'Z' codestreams, so `xyz12le` (DCP pictures) is covered
by a unit test in `decode.rs` and checked against real DCPs.

prores_ks writes the matrix and range but not primaries and transfer; ProRes 4444 comes out as
`yuva444p12le`.
