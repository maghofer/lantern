# Fetch the WiX Toolset Lantern's installer is built with (the `wix` command line tool and its UI
# extension, 6.0.2, from nuget.org). No .NET SDK is needed: the tool runs on the installed .NET 8
# (or newer) runtime.
#
#   powershell -ExecutionPolicy Bypass -File scripts\get-wix.ps1
#
# Puts them in third_party\wix (git-ignored); scripts\build-installer.ps1 uses them from there.
# Each download is checked against the SHA-512 nuget.org publishes for the package.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $root 'third_party\wix'
$version = '6.0.2'
New-Item -ItemType Directory -Force $dest | Out-Null

foreach ($id in 'wix', 'wixtoolset.ui.wixext') {
    $file = Join-Path $dest "$id.$version.nupkg"
    $url = "https://api.nuget.org/v3-flatcontainer/$id/$version/$id.$version.nupkg"
    Write-Host "Downloading $id $version ..."
    Invoke-WebRequest -Uri $url -OutFile $file -UseBasicParsing
    # nuget.org publishes the SHA-512 (base64) of each package in its registration index.
    $reg = Invoke-RestMethod -Uri "https://api.nuget.org/v3/registration5-gz-semver2/$id/$version.json" -UseBasicParsing
    $entry = Invoke-RestMethod -Uri $reg.catalogEntry -UseBasicParsing
    $want = $entry.packageHash
    $bytes = for ($i = 0; $i -lt 128; $i += 2) { [Convert]::ToByte((Get-FileHash $file -Algorithm SHA512).Hash.Substring($i, 2), 16) }
    $have = [Convert]::ToBase64String($bytes)
    if ($want -ne $have) { throw "checksum mismatch for $id ${version}: expected $want, got $have" }
    $out = Join-Path $dest $id
    if (Test-Path $out) { Remove-Item -Recurse -Force $out }
    Copy-Item $file "$file.zip"
    Expand-Archive "$file.zip" -DestinationPath $out
    Remove-Item "$file.zip"
}

$wixdll = Get-ChildItem (Join-Path $dest 'wix') -Recurse -Filter 'wix.dll' | Select-Object -First 1
if (-not $wixdll) { throw 'wix.dll not found in the package' }
Write-Host "wix:" (& dotnet $wixdll.FullName --version)
Write-Host "Done. Build the installer with scripts\build-installer.ps1."
