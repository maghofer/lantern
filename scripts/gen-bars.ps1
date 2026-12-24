# Colour-bar movies with known matrices and tags, for checking the vectorscope and the YUV matrix
# Lantern picks (testdata\generated\movies, git-ignored).
#
#   powershell -ExecutionPolicy Bypass -File scripts\gen-bars.ps1 [-Ffmpeg <path>]
#
# Needs a full FFmpeg build with OpenH264; the small one Lantern ships has no such encoder.
#
# The bars are drawn in RGB (format=gbrp right after the source, so no matrix is involved yet) and
# converted to Y'CbCr with the matrix named in the file's tags:
#   bars709_100.mp4  1920x1080 25 fps, 100 % bars, BT.709, limited range   (bars on the 100 % targets)
#   bars709_75.mp4   1920x1080 25 fps,  75 % bars, BT.709, limited range   (bars on the 75 % targets)
#   bars601_100.mp4   720x576  25 fps, 100 % bars, BT.601 (bt470bg), limited range
# The older movies there were made by hand without tags and with ffmpeg's default BT.601
# conversion; Lantern reads untagged HD as BT.709, so their bars miss the targets slightly.

param(
    [string]$Ffmpeg = 'ffmpeg',
    [string]$Out = "$PSScriptRoot\..\testdata\generated\movies"
)
$ErrorActionPreference = 'Stop'
if (-not (Get-Command $Ffmpeg -ErrorAction SilentlyContinue)) { throw "ffmpeg not found: put a full build on PATH or pass -Ffmpeg <path>" }
New-Item -ItemType Directory -Force $Out | Out-Null

function Bars([string]$source, [string]$size, [string]$matrix, [string]$tag, [string]$primaries, [string]$trc, [string]$name) {
    $vf = "format=gbrp,scale=out_color_matrix=${matrix}:out_range=tv,format=yuv420p"
    & $Ffmpeg -hide_banner -loglevel error -y -f lavfi -i "${source}=size=${size}:rate=25:duration=10" `
        -vf $vf -c:v libopenh264 -b:v 8M `
        -colorspace $tag -color_primaries $primaries -color_trc $trc -color_range tv `
        -movflags +write_colr (Join-Path $Out $name)
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for $name" }
    Write-Host "made $name"
}

Bars 'pal100bars' '1920x1080' 'bt709' 'bt709' 'bt709' 'bt709' 'bars709_100.mp4'
Bars 'pal75bars' '1920x1080' 'bt709' 'bt709' 'bt709' 'bt709' 'bars709_75.mp4'
Bars 'pal100bars' '720x576' 'bt601' 'bt470bg' 'bt470bg' 'gamma28' 'bars601_100.mp4'
