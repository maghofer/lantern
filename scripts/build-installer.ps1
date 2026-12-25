# Build Lantern's installer: a per-user MSI in dist\.
#
#   powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1 [-NoBuild]
#
# Needs FFmpeg (scripts\get-ffmpeg.ps1) and WiX (scripts\get-wix.ps1). Builds the release app (unless
# -NoBuild), collects the licence texts (scripts\collect-licenses.ps1), then builds
# installer\Lantern.wxs with WiX. The MSI is not signed; set
# LANTERN_SIGN_PFX (and LANTERN_SIGN_PASSWORD) to sign it with signtool once there is a certificate.
#
# Silent install of the MSI (all file-type groups are features; Main is required):
#   msiexec /i dist\Lantern-<version>.msi /qn ADDLOCAL=Main,Context,AssocSeq
# Uninstall: msiexec /x dist\Lantern-<version>.msi /qn   (settings and markers are never removed)
#
# -UpdateDir is the release folder the app looks in for newer versions, e.g. '\\server\share\Lantern'
# (built in as the default of the update.folder setting); scripts\publish-release.ps1 puts releases
# there. Without it the app looks for newer versions on GitHub, unless the setting names a folder.
#
# The public installer is built by .github\workflows\ci.yml with this script, without -UpdateDir.

# -TestUpdate also builds the same program as version 99.0.0 in dist\test, for scripts\test-installer.ps1.

param([switch]$NoBuild, [string]$UpdateDir = '', [switch]$TestUpdate)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$manifest = Get-Content (Join-Path $root 'Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"') { throw 'no version in Cargo.toml' }
$version = $Matches[1]

if (-not $NoBuild) {
    # Read at compile time (option_env!); cargo rebuilds when it changes.
    $env:LANTERN_UPDATE_DIR = $UpdateDir
    cargo build --release -p lantern-app
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
}
$bin = Join-Path $root 'target\release'
if (-not (Test-Path (Join-Path $bin 'lantern.exe'))) { throw "lantern.exe is not in $bin (build the app first)" }
# The DLLs come from the FFmpeg folder itself, so nothing left in target\ can slip in.
$config = Get-Content (Join-Path $root '.cargo\config.toml') -Raw
if ($config -notmatch 'FFMPEG_DLL_PATH = \{ value = "([^"]+)/lib"') { throw 'no FFMPEG_DLL_PATH in .cargo\config.toml' }
$ffmpeg = Join-Path $root ($Matches[1] -replace '/', '\')
if (-not (Test-Path (Join-Path $ffmpeg 'bin\avcodec-*.dll'))) { throw "no FFmpeg in ${ffmpeg}: run scripts\get-ffmpeg.ps1" }

$wix = Get-ChildItem (Join-Path $root 'third_party\wix\wix') -Recurse -Filter 'wix.dll' -ErrorAction SilentlyContinue | Select-Object -First 1
$ext = Get-ChildItem (Join-Path $root 'third_party\wix\wixtoolset.ui.wixext') -Recurse -Filter 'WixToolset.UI.wixext.dll' -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $wix -or -not $ext) { throw 'WiX is not in third_party\wix: run scripts\get-wix.ps1' }

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$licenses = Join-Path $dist 'licenses'
& (Join-Path $PSScriptRoot 'collect-licenses.ps1') -Out $licenses -Ffmpeg $ffmpeg
$msi = Join-Path $dist "Lantern-$version.msi"
$args = @($wix.FullName, 'build', (Join-Path $root 'installer\Lantern.wxs'), '-arch', 'x64', '-ext', $ext.FullName,
    '-d', "Version=$version", '-d', "BinDir=$bin", '-d', "FfmpegDir=$ffmpeg\bin", '-d', "LicenseDir=$licenses", '-o', $msi)
$icon = Join-Path $root 'assets\lantern.ico'
if (Test-Path $icon) { $args += @('-d', "IconFile=$icon") }
& dotnet @args
if ($LASTEXITCODE -ne 0) { throw 'wix build failed' }
if ($TestUpdate) {
    $newer = Join-Path $dist 'test\Lantern-99.0.0.msi'
    & dotnet @($args | ForEach-Object { if ($_ -eq "Version=$version") { 'Version=99.0.0' } elseif ($_ -eq $msi) { $newer } else { $_ } })
    if ($LASTEXITCODE -ne 0) { throw 'wix build of the test update failed' }
}

if ($env:LANTERN_SIGN_PFX) {
    $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin" -Recurse -Filter signtool.exe | Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName | Select-Object -Last 1
    if (-not $signtool) { throw 'signtool.exe not found (Windows SDK)' }
    & $signtool.FullName sign /f $env:LANTERN_SIGN_PFX /p $env:LANTERN_SIGN_PASSWORD /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 $msi
    if ($LASTEXITCODE -ne 0) { throw 'signing failed' }
    Write-Host 'Signed.'
} else {
    Write-Host 'Not signed (set LANTERN_SIGN_PFX to sign it).'
}
Write-Host "Built $msi ($([math]::Round((Get-Item $msi).Length / 1MB, 1)) MB)"
