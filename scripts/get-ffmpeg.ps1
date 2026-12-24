# Fetch the FFmpeg SDK Lantern builds against: the LGPL shared build from FFmpeg-Builds (formerly
# BtbN), FFmpeg 8.1, the newest release the `rsmpeg` bindings support.
#
#   powershell -ExecutionPolicy Bypass -File scripts\get-ffmpeg.ps1
#
# Puts it in third_party\ffmpeg-n8.1-lgpl-shared (git-ignored): DLLs, headers, import libraries,
# plus the pre-generated Rust binding for exactly these headers (so no Clang is needed). The
# download is checked against the checksum the project publishes; an LGPL build is verified.
# .cargo\config.toml points the build there. Run once per checkout, and again to update.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$third = Join-Path $root 'third_party'
$dest = Join-Path $third 'ffmpeg-n8.1-lgpl-shared'
$name = 'ffmpeg-n8.1-latest-win64-lgpl-shared-8.1.zip'
$base = 'https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest'
$zip = Join-Path $third "dl\$name"

New-Item -ItemType Directory -Force (Join-Path $third 'dl') | Out-Null
Write-Host "Downloading $name ..."
Invoke-WebRequest -Uri "$base/$name" -OutFile $zip -UseBasicParsing
$sums = (Invoke-WebRequest -Uri "$base/checksums.sha256" -UseBasicParsing).Content
if ($sums -is [byte[]]) { $sums = [System.Text.Encoding]::UTF8.GetString($sums) }
$line = ($sums -split "`n") | Where-Object { $_ -match [regex]::Escape($name) } | Select-Object -First 1
if (-not $line) { throw "no checksum published for $name" }
$want = ($line -split '\s+')[0].ToLower()
$have = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
if ($want -ne $have) { throw "checksum mismatch for ${name}: expected $want, got $have" }

$tmp = Join-Path $third 'unpack'
if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
Expand-Archive $zip -DestinationPath $tmp
if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
Move-Item (Get-ChildItem $tmp | Select-Object -First 1).FullName $dest
Remove-Item -Recurse -Force $tmp

$cfg = & (Join-Path $dest 'bin\ffmpeg.exe') -hide_banner -version | Out-String
if ($cfg -match '--enable-gpl' -or $cfg -match '--enable-nonfree') { throw 'this FFmpeg build is GPL or nonfree; Lantern ships LGPL only' }

# The binding of the rusty_ffmpeg version in Cargo.lock (8.0 headers; the 8.1 DLLs are
# compatible, same major versions). rsmpeg 0.18 does not build with the 8.1 binding.
Push-Location $root
cargo fetch --quiet
Pop-Location
$registry = Join-Path ($(if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' })) 'registry\src'
$lock = Get-Content (Join-Path $root 'Cargo.lock') -Raw
if ($lock -notmatch 'name = "rusty_ffmpeg"\s+version = "([^"]+)"') { throw 'rusty_ffmpeg is not in Cargo.lock' }
$rusty = "rusty_ffmpeg-$($Matches[1])"
$binding = Get-ChildItem $registry -Directory | ForEach-Object { Join-Path $_.FullName "$rusty\src\binding.rs" } | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $binding) { throw 'rusty_ffmpeg binding.rs not found; run cargo fetch' }
# The shipped binding was generated on macOS, where C enums are unsigned; with MSVC they are signed
# (same size and layout), and rsmpeg's MSVC code expects that. So enum types (type aliases that have
# constants) become c_int, which is what bindgen would generate here. Plain `unsigned int` stays.
$text = Get-Content $binding -Raw -Encoding UTF8
$enums = @{}
foreach ($m in [regex]::Matches($text, 'pub const \w+: (\w+) = -?\d+;')) { $enums[$m.Groups[1].Value] = $true }
$text = [regex]::Replace($text, 'pub type (\w+) = ::std::os::raw::c_uint;', {
    param($m)
    if ($enums.ContainsKey($m.Groups[1].Value)) { "pub type $($m.Groups[1].Value) = ::std::os::raw::c_int;" } else { $m.Value }
})
# The binding was generated on macOS, whose errno numbers differ from Windows (the FFmpeg DLLs use
# the Windows CRT's). EAGAIN matters: decoding returns AVERROR(EAGAIN) for "send more input", and
# with macOS's 35 instead of 11 rsmpeg would report it as an error.
$errno = @{ EAGAIN = 11; EWOULDBLOCK = 140; ENOSYS = 40; ETIMEDOUT = 138; ENOTSUP = 129; ECONNREFUSED = 107; ECONNRESET = 108 }
foreach ($k in $errno.Keys) {
    $text = [regex]::Replace($text, "pub const $k`: u32 = \d+;", "pub const $k`: u32 = $($errno[$k]);")
}
[System.IO.File]::WriteAllText((Join-Path $dest 'binding.rs'), $text)

# The shipped .lib files are MinGW-style import libraries. MSVC links them, but /DELAYLOAD does
# not see their imports, so Lantern would load FFmpeg at start-up. Make MSVC import libraries from
# the .def files (lib.exe from the Visual Studio build tools).
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$libexe = & $vswhere -latest -products * -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\lib.exe' | Select-Object -First 1
if (-not $libexe) { throw 'lib.exe not found (Visual Studio C++ build tools)' }
$libdir = Join-Path $dest 'lib'
foreach ($def in Get-ChildItem $libdir -Filter *.def) {
    $short = $def.BaseName -replace '-\d+$', ''
    & $libexe /nologo /machine:x64 "/def:$($def.FullName)" "/name:$($def.BaseName).dll" "/out:$(Join-Path $libdir "$short.lib")" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "lib.exe failed for $($def.Name)" }
    Remove-Item (Join-Path $libdir "$short.exp") -ErrorAction SilentlyContinue
}

# rusty_ffmpeg's build script does not watch the binding file: rebuild it and rsmpeg.
Push-Location $root
cargo clean --quiet -p rusty_ffmpeg -p rsmpeg
cargo clean --quiet --release -p rusty_ffmpeg -p rsmpeg
Pop-Location
Write-Host "FFmpeg SDK ready in $dest"
