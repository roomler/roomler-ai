# #3331 - each package has one folder, and one given on the command line is not used.
# Up to 0.4.261 the install folder was a public property, APPLICATIONFOLDER, so an
# administrator or a deployment tool could put the per-Machine package anywhere. The
# daemon tells which package it is from by the folder it runs from, so such a device
# fetched the per-User package at every update: it never updated, and said that it had.
#
# Five runs of msiexec: the package with the property, an update over it, a package that
# still takes a folder (put elsewhere: the control of the property itself), this package
# over that one, and the uninstall. Runs on a throwaway Windows runner, as an
# administrator, with no Roomler product installed, and leaves none.
. $env:INSTALLER_RUN
. $env:PM_CELLS
. "$PSScriptRoot\chance-3010.ps1"
$ErrorActionPreference = 'Stop'
$folder = "$env:ProgramFiles\Roomler"
$elsewhere = "$env:SystemDrive\smoke-elsewhere\Roomler"
$put = "ENABLE_SYSTEM_CONTEXT=0 APPLICATIONFOLDER=$elsewhere"
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#3331, one folder::$what" }

# The package as it was up to 0.4.261: its folder's Id is the public property.
function Set-FolderToChoose([string]$path) {
  if (Get-MsiValue $path "SELECT ``DefaultDir`` FROM ``Directory`` WHERE ``Directory``='APPLICATIONFOLDER'") { return }
  $name = Get-MsiValue $path "SELECT ``DefaultDir`` FROM ``Directory`` WHERE ``Directory``='RoomlerFolder'"
  $onPath = Get-MsiValue $path "SELECT ``Value`` FROM ``Environment`` WHERE ``Environment``='TunnelPathEnvPerMachine'"
  if (-not $name -or $onPath -notlike '*`[RoomlerFolder`]*') { throw "no control to make: the package's folder is '$name', and PATH takes '$onPath'" }
  Edit-Msi $path @(
    "INSERT INTO ``Directory`` (``Directory``, ``Directory_Parent``, ``DefaultDir``) VALUES ('APPLICATIONFOLDER', 'ProgramFiles64Folder', '$name')",
    "UPDATE ``Component`` SET ``Directory_``='APPLICATIONFOLDER' WHERE ``Directory_``='RoomlerFolder'",
    "UPDATE ``Environment`` SET ``Value``='$($onPath.Replace('RoomlerFolder', 'APPLICATIONFOLDER'))' WHERE ``Environment``='TunnelPathEnvPerMachine'",
    "DELETE FROM ``Directory`` WHERE ``Directory``='RoomlerFolder'"
  )
}

# One run of msiexec, and its exit code in $ended. A 3010 is no end of this step: a file
# that somebody had open for a moment can wait for the boot (#5216). What it reads is read
# after that end too, and what waits has to be named.
$ended = 0
function Start-Msi([string]$verb, [string]$label, [string]$msi, [string]$props) {
  $script:ended = 0
  try { Invoke-Msi $verb $msi (Join-Path $logDir "$label.log") $props -NoAnnotation } catch {
    if ($_.Exception.Message -notlike '*exited 3010*') { throw }
    $script:ended = 3010
    Write-Host "${label}: msiexec exited 3010"
  }
}
# An install names it itself, in its last step's line: the rule of every other upgrade here.
function Install([string]$label, [string]$msi, [string]$props) {
  Start-Msi '/i' $label $msi $props
  Get-StepFaults -Exit $ended -Log @(Get-Content -LiteralPath (Join-Path $logDir "$label.log")) | ForEach-Object { Add-Wrong "${label}: $_" }
}

# Where the program is, what the service starts and runs, and what PATH names.
function Get-Place([string]$label, [string]$version) {
  Assert-Mode $label $false $version
  $service = Get-CimInstance Win32_Service -Filter "Name='Roomler'" -OperationTimeoutSec 30
  $runs = (Get-CimInstance Win32_Process -Filter "ProcessId=$($service.ProcessId)" -OperationTimeoutSec 30).ExecutablePath
  $both = $folder, $elsewhere
  $place = [pscustomobject]@{
    Program = @($both | Where-Object { Test-Path -LiteralPath (Join-Path $_ 'roomlerd.exe') }) -join ' and '
    Starts = @($both | Where-Object { $service.PathName -like "*$_\roomlerd.exe*" }) -join ' and '
    Runs = "$(if ($runs) { Split-Path -Parent $runs })"
    Path = @([Environment]::GetEnvironmentVariable('PATH', 'Machine') -split ';' | ForEach-Object { $_.TrimEnd('\') } | Where-Object { $_ -in $both }) -join ' and '
  }
  Write-Host "${label}: the program is in $($place.Program); the service starts it from $($place.Starts) and runs it from $($place.Runs); PATH names $($place.Path)"
  $place
}
function Test-Place([string]$label, [string]$version, [string]$want) {
  $place = Get-Place $label $version
  foreach ($what in 'Program', 'Starts', 'Runs', 'Path') {
    if ($place.$what -ne $want) { Add-Wrong "${label}: $what is '$($place.$what)', want '$want'" }
  }
}

$f1 = New-Release '0.4.9301' 'folder-1.msi'
$f2 = New-Release '0.4.9302' 'folder-2.msi'
$f3 = New-Release '0.4.9303' 'folder-3.msi'
$f4 = New-Release '0.4.9304' 'folder-4.msi'
Set-FolderToChoose $f3
if (Test-Path -LiteralPath $elsewhere) { throw "$elsewhere is there before the first run" }

# 1. This package, with the property: the one folder it has.
Install 'folder-1-given' $f1 $put
Test-Place 'folder-1-given' '0.4.9301' $folder

# 2. The update over it, as the updater runs it: it stays there.
Install 'folder-2-update' $f2 ''
Test-Place 'folder-2-update' '0.4.9302' $folder

# 3. The control: a package that takes a folder goes where the same property says, or
#    the cells around this one prove nothing.
Install 'folder-3-elsewhere' $f3 $put
if ((Get-Place 'folder-3-elsewhere' '0.4.9303').Program -ne $elsewhere) { throw 'CONTROL FAILED: a package that takes a folder is not in the one it was given' }

# 4. This package over that install, with the same command line: it comes back. What
#    stays in the other folder is what no package put there: the desktop companion, and
#    what the daemon notes beside it.
Set-Content -LiteralPath (Join-Path $elsewhere 'roomler-desktop.exe') -Value 'smoke' -Encoding ascii
Install 'folder-4-back' $f4 $put
Test-Place 'folder-4-back' '0.4.9304' $folder
$left = @(Get-ChildItem -LiteralPath $elsewhere -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
Write-Host "folder-4-back: left in the other folder: $(if ($left) { $left -join ', ' } else { 'nothing' })"
$waits = @(Get-Pending $elsewhere)
$waits | ForEach-Object { Write-Host "folder-4-back: waits for the boot: $_" }
$ours = @($left | Where-Object { $name = $_; $name -notlike 'roomler-desktop.exe*' -and -not ($waits -like "*\$name -> (delete)") })
if ($ours) { Add-Wrong "folder-4-back: the package left $($ours -join ', ') in the other folder" }
if ($left -notcontains 'roomler-desktop.exe') { Add-Wrong 'folder-4-back: the companion in the other folder is gone, which no step of the package takes' }

# 5. And it leaves. An uninstall has no such last step, so what waits is read from Windows'
#    own list: a roomlerd.exe that is still there has to go at the boot.
Start-Msi '/x' 'folder-5-uninstall' $f4 ''
foreach ($where in $folder, $elsewhere) {
  if (-not (Test-Path -LiteralPath (Join-Path $where 'roomlerd.exe'))) { continue }
  if ($ended -eq 3010 -and @(Get-Pending $where) -like '*\roomlerd.exe -> (delete)') { Write-Host "folder-5-uninstall: roomlerd.exe in $where goes at the boot" }
  else { Add-Wrong "folder-5-uninstall: roomlerd.exe is still in $where" }
}
if (Get-Service Roomler -ErrorAction SilentlyContinue) { Add-Wrong 'folder-5-uninstall: the Roomler service survived' }
Remove-Item -LiteralPath (Split-Path -Parent $elsewhere) -Recurse -Force -ErrorAction SilentlyContinue

if ($wrong) { throw "#3331: $($wrong -join ' | ')" }
Write-Host 'OK: the package goes to its one folder whatever the command line says, stays there, and brings an install from another folder back'
