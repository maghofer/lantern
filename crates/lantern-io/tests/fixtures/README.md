# Real-scan fixtures

64x64 crops of real scans, used by `../real_scans.rs`. Each `.dpx` keeps the original
header (image size, original size and file size patched; file, project and device names, the keycode
prefix and the scanner's user data replaced or cleared) and the original pixel bytes
(packed 12-bit crops start and end on 8-pixel boundaries, so no bits are re-packed). The matching
`.ffmpeg.*` file is FFmpeg 9.0.2's decode of that crop (`-f rawvideo -pix_fmt` `gbrp12le`,
`gbrap12le`, `gray12le` or `gbrp10le`), the independent reference for the pixel values.

| File | Source | Format |
|---|---|---|
| `diamant_rgb12_packed_be.dpx` | DIAMANT Filmrestoration V2.2 output, crop x 1536, y 96 | RGB, 12-bit, packing 0, big-endian, TC 01:00:04:23 @ 25 |
| `arriscan_rgba12_packed_be.dpx` | ARRISCAN XT scan, 16 mm, crop x 64, y 0 | RGBA (A is probably the infrared dirt channel), 12-bit, packing 0, big-endian, TC 01:00:00:10 @ 25, KeyKode 12 45 123456 1939+13 |
| `arriscan_mono12_packed_be.dpx` | ARRISCAN XT scan, 35 mm full aperture 4096 x 3112, crop x 128, y 0 | Luma, 12-bit, packing 0, big-endian, TC 01:00:00:09 @ 25, keycode fields all zeros |
| `diamant_rgb10_filleda_be.dpx`, `_le.dpx` | DIAMANT-Film Restoration V17.1.0 output, crop x 256, y 128 | RGB, 10-bit, packing 1 (method A), big- and little-endian, TC 00:59:58:00 @ 25; one shared reference |
