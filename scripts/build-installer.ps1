# Build Lantern's installer: a per-user MSI in dist\.
#
#   powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1 [-NoBuild]
#
# Needs the FFmpeg SDK (scripts\get-ffmpeg.ps1) and WiX (scripts\get-wix.ps1). Builds the release
# app (unless -NoBuild), then installer\Lantern.wxs with WiX. The MSI is not signed; set
# LANTERN_SIGN_PFX (and LANTERN_SIGN_PASSWORD) to sign it with signtool once there is a certificate.
#
# Silent install of the MSI (all file-type groups are features; Main is required):
#   msiexec /i dist\Lantern-<version>.msi /qn ADDLOCAL=Main,Context,AssocSeq
# Uninstall: msiexec /x dist\Lantern-<version>.msi /qn   (settings and markers are never removed)
#
# -UpdateDir is the release folder the app looks in for newer versions, e.g. '\\server\share\Lantern'
# (built in as the default of the update.folder setting); scripts\publish-release.ps1 puts releases
# there. Without it the app never checks unless the setting names a folder.

param([switch]$NoBuild, [string]$UpdateDir = '')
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
foreach ($f in 'lantern.exe', 'FFmpeg-LICENSE.txt') {
    if (-not (Test-Path (Join-Path $bin $f))) { throw "$f is not in $bin (build the app first)" }
}

$wix = Get-ChildItem (Join-Path $root 'third_party\wix\wix') -Recurse -Filter 'wix.dll' -ErrorAction SilentlyContinue | Select-Object -First 1
$ext = Get-ChildItem (Join-Path $root 'third_party\wix\wixtoolset.ui.wixext') -Recurse -Filter 'WixToolset.UI.wixext.dll' -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $wix -or -not $ext) { throw 'WiX is not in third_party\wix: run scripts\get-wix.ps1' }

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$msi = Join-Path $dist "Lantern-$version.msi"
$args = @($wix.FullName, 'build', (Join-Path $root 'installer\Lantern.wxs'), '-arch', 'x64', '-ext', $ext.FullName,
    '-d', "Version=$version", '-d', "BinDir=$bin", '-o', $msi)
$icon = Join-Path $root 'assets\lantern.ico'
if (Test-Path $icon) { $args += @('-d', "IconFile=$icon") }
& dotnet @args
if ($LASTEXITCODE -ne 0) { throw 'wix build failed' }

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
