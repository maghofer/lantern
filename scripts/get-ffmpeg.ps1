# Fetch the FFmpeg that Lantern is built with: our own LGPL build (scripts/build-ffmpeg.sh), from a
# release of this repository that also holds its complete source.
#
#   powershell -ExecutionPolicy Bypass -File scripts\get-ffmpeg.ps1
#
# Puts it in third_party\ffmpeg-<version> (git-ignored): DLLs, headers, import libraries, licences,
# plus the pre-generated Rust binding for these headers (so no Clang is needed). The version and its
# checksum are fixed here; .cargo\config.toml points the build there. Run once per checkout, and
# again when the version changes.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$version = '8.1.4-1'
$sha256 = 'dc70e0836fc7adf59f7091747a223e315bb328cdf2eaada01ba29fdfd0e3295e'
$repo = 'maghofer/lantern'

$root = Split-Path -Parent $PSScriptRoot
$third = Join-Path $root 'third_party'
$dest = Join-Path $third "ffmpeg-$version"
$tag = "ffmpeg-$version"
$name = "ffmpeg-$version-win64.zip"
$zip = Join-Path $third "dl\$name"

function Test-Download { (Test-Path $zip) -and ((Get-FileHash $zip -Algorithm SHA256).Hash -eq $sha256) }

New-Item -ItemType Directory -Force (Join-Path $third 'dl') | Out-Null
if (-not (Test-Download)) {
    Write-Host "Downloading $name ..."
    try {
        Invoke-WebRequest -Uri "https://github.com/$repo/releases/download/$tag/$name" -OutFile $zip -UseBasicParsing
    } catch {
        # A private copy of the repository needs a sign-in: the GitHub CLI has one.
        if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw }
        gh release download $tag --repo $repo --pattern $name --dir (Join-Path $third 'dl') --clobber
        if ($LASTEXITCODE -ne 0) { throw "could not download $name" }
    }
    if (-not (Test-Download)) { throw "checksum mismatch for $name" }
}

$tmp = Join-Path $third 'unpack'
if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
Expand-Archive $zip -DestinationPath $tmp
if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
Move-Item (Get-ChildItem $tmp | Select-Object -First 1).FullName $dest
Remove-Item -Recurse -Force $tmp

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
