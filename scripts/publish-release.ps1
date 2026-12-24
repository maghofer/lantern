# Publish the installer built by scripts\build-installer.ps1 to a release folder.
#
#   powershell -ExecutionPolicy Bypass -File scripts\publish-release.ps1 -Dir \\server\share\Lantern -Notes "What changed"
#
# Copies dist\Lantern-<version>.msi into the folder and then replaces latest.toml there (written
# under another name and renamed, so a Lantern reading it never sees half a file). Running Lanterns
# that look in this folder offer the new version (15 s after start, then every
# 4 hours). Refuses a version that is not newer than the one already published.
#
# -Dir is the folder given to build-installer.ps1 as -UpdateDir, or a test folder.

param(
    [Parameter(Mandatory)][string]$Dir,
    [string]$Notes = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$manifest = Get-Content (Join-Path $root 'Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"') { throw 'no version in Cargo.toml' }
$version = $Matches[1]
$msiName = "Lantern-$version.msi"
$msi = Join-Path $root "dist\$msiName"
if (-not (Test-Path $msi)) { throw "$msi does not exist: run scripts\build-installer.ps1 first" }
if (-not (Test-Path $Dir)) { throw "release folder $Dir is not reachable" }

function Parse-Version([string]$v) { [version]($v.Trim()) }
$latest = Join-Path $Dir 'latest.toml'
if (Test-Path $latest) {
    $old = Get-Content $latest -Raw
    if ($old -match '(?m)^version\s*=\s*"([^"]+)"' -and (Parse-Version $Matches[1]) -ge (Parse-Version $version)) {
        throw "version $version is not newer than the published $($Matches[1]): raise the version in Cargo.toml"
    }
}

Copy-Item $msi (Join-Path $Dir $msiName) -Force

# TOML multi-line literal string: anything but three single quotes in a row.
if ($Notes.Contains("'''")) { throw "the notes must not contain '''" }
$text = "version = `"$version`"`r`nmsi = `"$msiName`"`r`nnotes = '''`r`n$Notes`r`n'''`r`n"
$tmp = Join-Path $Dir 'latest.toml.tmp'
[System.IO.File]::WriteAllText($tmp, $text, (New-Object System.Text.UTF8Encoding $false))
Move-Item $tmp $latest -Force
Write-Host "Published Lantern $version to $Dir"
