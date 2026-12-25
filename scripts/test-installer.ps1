# Install dist\Lantern-<version>.msi for this user, check what arrives, start Lantern for a moment and
# uninstall again. Then install it into another folder and let Lantern update itself to
# dist\test\Lantern-99.0.0.msi (scripts\build-installer.ps1 -TestUpdate). For GitHub's machines: on your own PC it would replace the Lantern you use.

$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'only for CI: this uninstalls Lantern at the end' }
$root = Split-Path -Parent $PSScriptRoot
$msi = @(Get-ChildItem (Join-Path $root 'dist\Lantern-*.msi'))
if ($msi.Count -ne 1) { throw "expected one installer in dist, found $($msi.Count)" }
$log = Join-Path $env:TEMP 'lantern-msi.log'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Lantern'

function Invoke-Msi([string]$mode, [string]$file = $msi[0].FullName, [string]$more = '') {
    $p = Start-Process msiexec.exe -ArgumentList "$mode `"$file`" $more /qn /norestart /l*v `"$log`"" -Wait -PassThru
    if ($p.ExitCode -ne 0) { Get-Content $log -Tail 60; throw "msiexec $mode failed: $($p.ExitCode)" }
}

Invoke-Msi '/i'
Get-ChildItem $dir -Recurse -File | ForEach-Object { '{0,12:N0}  {1}' -f $_.Length, $_.FullName.Substring($dir.Length + 1) }
foreach ($f in 'lantern.exe', 'avcodec-62.dll', 'avformat-62.dll', 'avutil-60.dll', 'swscale-9.dll', 'swresample-6.dll',
    'licenses\FFmpeg-LICENSE.txt', 'licenses\dav1d-LICENSE.txt', 'licenses\zlib-LICENSE.txt', 'licenses\mingw-w64-LICENSE.txt',
    'licenses\Rust-packages.txt', 'licenses\Rust-standard-library.html', 'licenses\Lantern-LICENSE-MIT.txt', 'licenses\Lantern-LICENSE-APACHE.txt') {
    if (-not (Test-Path (Join-Path $dir $f))) { throw "$f was not installed" }
}

# With a movie, so that the FFmpeg DLLs load as well.
$movie = Join-Path $root 'crates\lantern-movie\tests\fixtures\h264.mp4'
$app = Start-Process (Join-Path $dir 'lantern.exe') -ArgumentList "--new-window `"$movie`"" -PassThru
Start-Sleep -Seconds 20
$app.Refresh()
if ($app.HasExited) { throw "Lantern ended by itself with exit code $($app.ExitCode)" }
$loaded = @($app.Modules | Where-Object { $_.ModuleName -like 'avcodec-*' })
$from = if ($loaded.Count) { $loaded[0].FileName } else { 'not loaded' }
Write-Host "Lantern runs; avcodec: $from; window: '$($app.MainWindowTitle)'"
Stop-Process -Id $app.Id -Force
$app.WaitForExit()
if ($from -notlike "$dir\*") { throw 'the installed FFmpeg was not used for the movie' }

Invoke-Msi '/x'
if (Test-Path (Join-Path $dir 'lantern.exe')) { throw 'lantern.exe is still there after uninstalling' }
Write-Host 'Installed, started and uninstalled.'

# The update, as "Update now" does it once the new installer is on the disk (crates\lantern-app\src\install.rs).
function Get-Installed {
    # Windows Installer lists it for the machine, although it is installed for one user.
    $keys = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*'
    @(Get-ItemProperty $keys -ErrorAction SilentlyContinue | Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -eq 'Lantern' } | ForEach-Object { $_.DisplayVersion })
}
$newer = Join-Path $root 'dist\test\Lantern-99.0.0.msi'
$other = Join-Path $env:LOCALAPPDATA 'Lantern elsewhere'
$exe = Join-Path $other 'lantern.exe'
Invoke-Msi '/i' $msi[0].FullName "INSTALLFOLDER=`"$other`""
$version = @(Get-Installed)
if ($version.Count -ne 1) { throw "expected one Lantern in the list of programs, found $($version.Count)" }
if (-not (Test-Path $exe)) { throw "Lantern was not installed in $other" }
$old = Start-Process $exe -ArgumentList '--new-window' -PassThru
Start-Sleep -Seconds 8

# What Lantern puts into %TEMP%.
$temp = Join-Path $env:TEMP 'Lantern-update'
New-Item -ItemType Directory -Force $temp | Out-Null
$local = Join-Path $temp 'Lantern-99.0.0.msi'
$helper = Join-Path $temp 'lantern-update.exe'
Copy-Item $newer $local
Copy-Item $exe $helper
Start-Process $helper -ArgumentList "--install-update $($old.Id) `"$local`" `"$exe`"" -WorkingDirectory $temp
Start-Sleep -Seconds 5
if ("$(Get-Installed)" -ne "$version") { throw 'the update did not wait for Lantern to close' }
$old.Refresh()
if ($old.HasExited) { throw 'Lantern was closed by the update' }
$old.CloseMainWindow() | Out-Null
if (-not $old.WaitForExit(20000)) { throw 'Lantern did not close' }

$new = $null
for ($i = 0; $i -lt 90 -and -not $new; $i++) {
    Start-Sleep -Seconds 1
    $new = Get-Process lantern -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe } | Select-Object -First 1
}
if (-not $new) { Get-Content (Join-Path $temp 'install.log') -Tail 60 -ErrorAction SilentlyContinue; throw 'Lantern did not start again after the update' }
$now = @(Get-Installed)
Write-Host "Updated from $version to $($now -join ', ') in $other"
if ($now.Count -ne 1 -or $now[0] -ne '99.0.0') { throw 'the new version is not the one installed' }
if (Test-Path (Join-Path $dir 'lantern.exe')) { throw "the update went to $dir instead" }
for ($i = 0; $i -lt 40 -and (Test-Path $temp); $i++) { Start-Sleep -Seconds 1 }
if (Test-Path $temp) { throw "Lantern did not tidy up $temp" }
$new.Refresh()
if ($new.HasExited) { throw 'the updated Lantern ended by itself' }
Stop-Process -Id $new.Id -Force
$new.WaitForExit()
Invoke-Msi '/x' $newer
if (Test-Path $exe) { throw 'lantern.exe is still there after uninstalling the update' }
Write-Host 'Updated in place, started again and uninstalled.'
