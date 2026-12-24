# Collect the licence texts that go into the installer (the "licenses" folder next to lantern.exe).
# scripts\build-installer.ps1 runs it.
#
#   Lantern-LICENSE-MIT.txt, Lantern-LICENSE-APACHE.txt
#   Rust-packages.txt       every Rust package in lantern.exe, by cargo-about (about.toml lists the
#                           licences allowed; another one stops the build), then the texts it cannot
#                           place by itself: the built-in fonts and a few packages
#   Rust-standard-library.html
#   FFmpeg-LICENSE.txt and those of the libraries in its DLLs, from the FFmpeg folder

param([Parameter(Mandatory)][string]$Out, [Parameter(Mandatory)][string]$Ffmpeg)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Split-Path -Parent $PSScriptRoot

$version = '0.9.3'
$sha256 = '9e2942533ef1c592c4a70bdb384cae1550a3f5fc9ae40379b6662e3d2f16fe02'
$name = "cargo-about-$version-x86_64-pc-windows-msvc"
$tools = Join-Path $root 'third_party\cargo-about'
$about = Join-Path $tools "$name\cargo-about.exe"
if (-not (Test-Path $about)) {
    New-Item -ItemType Directory -Force $tools | Out-Null
    $archive = Join-Path $tools "$name.tar.gz"
    Write-Host "Downloading cargo-about $version ..."
    Invoke-WebRequest -Uri "https://github.com/EmbarkStudios/cargo-about/releases/download/$version/$name.tar.gz" -OutFile $archive -UseBasicParsing
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $sha256) { throw 'checksum mismatch for cargo-about' }
    & "$env:SystemRoot\System32\tar.exe" -xzf $archive -C $tools
    if ($LASTEXITCODE -ne 0) { throw 'could not unpack cargo-about' }
}

if (Test-Path $Out) { Remove-Item -Recurse -Force $Out }
New-Item -ItemType Directory -Force $Out | Out-Null
Copy-Item (Join-Path $root 'LICENSE-MIT') (Join-Path $Out 'Lantern-LICENSE-MIT.txt')
Copy-Item (Join-Path $root 'LICENSE-APACHE') (Join-Path $Out 'Lantern-LICENSE-APACHE.txt')
Copy-Item (Join-Path $Ffmpeg 'licenses\*') $Out
if (-not (Test-Path (Join-Path $Out 'FFmpeg-LICENSE.txt'))) { throw "no FFmpeg-LICENSE.txt in $Ffmpeg\licenses" }

$list = Join-Path $Out 'Rust-packages.txt'
Push-Location $root
try {
    & $about generate --locked --fail --manifest-path crates\lantern-app\Cargo.toml --config about.toml --output-file $list installer\licenses.hbs
    if ($LASTEXITCODE -ne 0) { throw 'cargo-about failed (a new licence? see about.toml)' }
    $packages = (cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc | Out-String | ConvertFrom-Json).packages
} finally {
    Pop-Location
}

# Files to add in full. cargo-about gives the first three a text without their copyright line, and
# does not look into the folder of the fonts.
$extra = @(
    @{ package = 'exr'; files = 'LICENSE*' }
    @{ package = 'dpi'; files = 'LICENSE*' }
    @{ package = 'libm'; files = 'LICENSE*' }
    @{ package = 'epaint_default_fonts'; files = 'fonts\*.txt' }
)
$text = New-Object System.Text.StringBuilder
foreach ($e in $extra) {
    foreach ($p in $packages | Where-Object { $_.name -eq $e.package }) {
        $files = @(Get-ChildItem (Join-Path (Split-Path -Parent $p.manifest_path) $e.files))
        if ($files.Count -eq 0) { throw "no licence files in $($p.name) $($p.version)" }
        foreach ($f in $files) {
            [void]$text.Append("`n$('=' * 78)`n$($p.name) $($p.version): $($f.Name)`n$('-' * 78)`n`n")
            [void]$text.Append([System.IO.File]::ReadAllText($f.FullName).Trim() + "`n")
        }
    }
}
if (-not $text.ToString().Contains('epaint_default_fonts')) { throw 'the font licences are missing' }
[System.IO.File]::AppendAllText($list, $text.ToString())

$std = Join-Path (rustc --print sysroot) 'share\doc\rust\COPYRIGHT-library.html'
if (-not (Test-Path $std)) { throw "$std is missing" }
Copy-Item $std (Join-Path $Out 'Rust-standard-library.html')
Write-Host "Licence texts in $Out"
