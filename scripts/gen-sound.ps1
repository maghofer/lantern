# Sound files for checking what Lantern opens on its own (waveform view), in testdata\generated\sound
# (git-ignored). Each channel gets its own tone, at its own level, so lanes can be told apart.
#
#   powershell -ExecutionPolicy Bypass -File scripts\gen-sound.ps1 [-Ffmpeg <path>]
#
# Needs a full FFmpeg build with LAME, Opus and Vorbis; the small one Lantern ships lacks them.
#
#   surround51.wav   6 ch (5.1, channel mask set) 48 kHz 24-bit, 20 s, BWF time reference 10:00:00:00
#   stereo_clip.wav  2 ch 48 kHz 16-bit, 10 s; the left channel clips (full scale) from 4 to 5 s
#   surround51.flac  same as surround51.wav
#   eight.w64        8 ch 96 kHz 32-bit float, 10 s, no channel names
#   stereo.mp3 / stereo.m4a (AAC) / stereo.opus / stereo.ogg (Vorbis) / stereo.mp2 / surround51.ac3 /
#   surround51.eac3 / stereo.aiff / stereo.caf / stereo.wv / mono.wma / stereo.mka

param(
    [string]$Ffmpeg = 'ffmpeg',
    [string]$Out = "$PSScriptRoot\..\testdata\generated\sound"
)
$ErrorActionPreference = 'Stop'
if (-not (Get-Command $Ffmpeg -ErrorAction SilentlyContinue)) { throw "ffmpeg not found: put a full build on PATH or pass -Ffmpeg <path>" }
New-Item -ItemType Directory -Force $Out | Out-Null

function Make([string]$name, [string[]]$a) {
    & $Ffmpeg -hide_banner -loglevel error -y @a (Join-Path $Out $name)
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for $name" }
    Write-Host "made $name"
}

# Six tones, falling levels, pulsing once a second so the lanes have shape.
$tones = 0..5 | ForEach-Object {
    $f = 220 * ($_ + 1); $v = 0.9 - 0.12 * $_
    "$v*sin(2*PI*$f*t)*(0.3+0.7*abs(sin(PI*t)))"
}
$six = "aevalsrc=" + ($tones -join '|') + ":s=48000:d=20:c=5.1"
Make "surround51.wav" @('-f', 'lavfi', '-i', $six, '-c:a', 'pcm_s24le', '-write_bext', '1', '-metadata', 'time_reference=1728000000')
Make "surround51.flac" @('-f', 'lavfi', '-i', $six, '-c:a', 'flac')
Make "surround51.ac3" @('-f', 'lavfi', '-i', $six, '-c:a', 'ac3', '-b:a', '448k')
Make "surround51.eac3" @('-f', 'lavfi', '-i', $six, '-c:a', 'eac3', '-b:a', '640k')

# Left: 0.5 sine, 1.5 (clipped to full scale) from 4 to 5 s. Right: quiet noise.
$clip = "aevalsrc='if(between(t,4,5),1.5,0.5)*sin(2*PI*440*t)|0.05*(random(0)-0.5)':s=48000:d=10:c=stereo"
Make "stereo_clip.wav" @('-f', 'lavfi', '-i', $clip, '-c:a', 'pcm_s16le')

$eight = "aevalsrc=" + ((0..7 | ForEach-Object { "$(0.9 - 0.1 * $_)*sin(2*PI*$(110 * ($_ + 1))*t)*abs(sin(PI*t/2))" }) -join '|') + ":s=96000:d=10"
Make "eight.w64" @('-f', 'lavfi', '-i', $eight, '-c:a', 'pcm_f32le')

$stereo = "aevalsrc='0.8*sin(2*PI*330*t)*abs(sin(PI*t))|0.4*sin(2*PI*550*t)*abs(cos(PI*t))':s=48000:d=10:c=stereo"
Make "stereo.mp3" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'libmp3lame', '-b:a', '192k')
Make "stereo.m4a" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'aac', '-b:a', '192k')
Make "stereo.opus" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'libopus')
Make "stereo.ogg" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'libvorbis')
Make "stereo.mp2" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'mp2', '-b:a', '256k')
Make "stereo.aiff" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'pcm_s24be')
Make "stereo.caf" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'alac')
Make "stereo.wv" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'wavpack')
Make "stereo.mka" @('-f', 'lavfi', '-i', $stereo, '-c:a', 'flac')
Make "mono.wma" @('-f', 'lavfi', '-i', "aevalsrc='0.7*sin(2*PI*440*t)':s=44100:d=10", '-c:a', 'wmav2', '-b:a', '128k')
