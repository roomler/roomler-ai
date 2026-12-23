# #5131 - a per-Machine update that fails while another program holds roomlerd.exe
# leaves the new release's copy of it, 60 MB, in the install folder. Windows Installer
# has put it there as TBM....tmp and scheduled its rename; the rollback takes the rename
# back and leaves the file. Nothing pending names it then, so no boot, no later update
# and no uninstall removed it. The service's host does: once it has seen it twice, a
# minute apart, with no install running. What a pending operation names stays.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"

# Windows Installer's copies in the install folder, each by its name and file id, and
# whether a pending operation names it.
function Get-Copies {
  $pending = @(Get-Pending)
  foreach ($f in @(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -like 'TBM*.tmp' })) {
    $id = (& fsutil.exe file queryFileID $f.FullName | Out-String).Trim()
    [pscustomobject]@{ Name = $f.Name; Is = "$($f.Name) $($id -replace '^.*\s', '')"; Size = $f.Length; Named = [bool]@($pending -like "*\$($f.Name)*") }
  }
}
function Get-Left { @(Get-Copies | Where-Object { -not $_.Named }) }
function Get-Waiting { @(Get-Copies | Where-Object { $_.Named }) }
function Write-Copies([string]$label) {
  Get-Copies | ForEach-Object { Write-Host "${label}: $($_.Is), $($_.Size) bytes, $(if ($_.Named) { 'waits for the boot' } else { 'nothing pending names it' })" }
  Get-Pending | ForEach-Object { Write-Host "${label}: pending: $_" }
}
# Until no copy is left that nothing pending names. The host looks as it starts, which
# is while the install still runs, a minute later, and a minute after that.
function Wait-Host([string]$label, [int]$seconds = 210) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while ($clock.Elapsed.TotalSeconds -lt $seconds -and (Get-Left)) { Start-Sleep -Seconds 2 }
  $left = Get-Left
  Write-Copies $label
  Write-Host ("{0}: after {1:n0} s nothing pending names {2} of the copies" -f $label, $clock.Elapsed.TotalSeconds, $left.Count)
  if ($left) { Add-Wrong "${label}: still in the folder after $seconds s, and nothing pending names it: $(($left | ForEach-Object Is) -join ', ')" }
}
# One upgrade that fails at EnableSystemContext, which this script's packages refuse,
# with roomlerd.exe held ($seconds as Start-Holder's). It has to leave a copy of its own.
function Invoke-FailedUpgrade([string]$label, [string]$msi, [int]$seconds) {
  $before = @(Get-Copies | ForEach-Object Is)
  $h = Start-Holder $label $seconds
  $exit = Invoke-Run $label "/i `"$msi`" /qn /norestart ENABLE_SYSTEM_CONTEXT=1"
  Stop-Holder $h
  Select-String -LiteralPath (Join-Path $logDir "$label.log") -Pattern 'Info 190[234]\..*(roomlerd\.exe|TB\w+\.tmp)', 'Executing op: FileUndoRebootReplace\(' |
    ForEach-Object { Write-Host "$($_.LineNumber): $($_.Line.Trim())" }
  Write-Copies $label
  $new = @(Get-Left | Where-Object { $_.Is -notin $before })
  Write-Host "${label}: msiexec exit $exit; copies this run left that nothing pending names: $($new.Count)"
  if ($exit -ne 1603 -or $new.Count -ne 1) { throw "${label}: msiexec exited $exit and left $($new.Count) copies that nothing pending names, want 1603 and one, or this cell proves nothing" }
}

$n1 = New-Release '0.4.9301' 'c1.msi'
$n2 = New-Release '0.4.9302' 'c2.msi'
foreach ($m in $n1, $n2) { Set-RefusedStep $m 'EnableSystemContext' 'enable-system-context' }
Invoke-Msi '/i' $n1 (Join-Path $logDir 'copies-0-first.log') ''
Assert-Mode 'copies-0-first' $false '0.4.9301'
if (Get-Copies) { Write-Copies 'copies-0-first'; throw 'copies-0-first: a copy is in the folder already, so these cells cannot tell their own apart' }

# 1. The program lets go before the rollback, so nothing waits for the boot: the copy
#    is all that is left, and once it is gone the uninstall leaves no folder.
Invoke-FailedUpgrade 'copies-1-let-go' $n2 -1
Assert-Mode 'copies-1-let-go' $false '0.4.9301'
Wait-Host 'copies-1-let-go'
if ((Invoke-Run 'copies-1-uninstall' "/x `"$n1`" /qn") -notin 0, 3010) { throw 'copies-1-uninstall failed' }
$stays = @(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue | ForEach-Object Name)
Write-Host "copies-1-uninstall: the folder is $(if (Test-Path -LiteralPath $folder) { "there, with: $($stays -join ', ')" } else { 'gone' })"
if (Test-Path -LiteralPath $folder) { Add-Wrong "copies-1-uninstall: the uninstall left the folder, with: $($stays -join ', ')" }

# 2. The program holds the file to the end. The rollback then leaves the old release's
#    file for the boot, as copies that a pending rename names. Those stay.
if ($stays) { Remove-Item -LiteralPath $folder -Recurse -Force }
Invoke-Msi '/i' $n1 (Join-Path $logDir 'copies-2-first.log') ''
Invoke-FailedUpgrade 'copies-2-held' $n2 0
Assert-Mode 'copies-2-held' $false '0.4.9301'
$waiting = @(Get-Waiting | ForEach-Object Is)
$pending = @(Get-Pending)
if (-not $waiting) { throw 'copies-2-held: no copy waits for the boot, so this cell cannot show that one stays' }
function Assert-Waiting([string]$label) {
  if ((@(Get-Waiting | ForEach-Object Is) -join '|') -ne ($waiting -join '|')) { Add-Wrong "${label}: of the copies that wait for the boot, $($waiting -join ', '), there are left: $(@(Get-Waiting | ForEach-Object Is) -join ', ')" }
  if ((@(Get-Pending) -join '|') -ne ($pending -join '|')) { Add-Wrong "${label}: what waits for the boot changed from $($pending -join '; ') to $(@(Get-Pending) -join '; ')" }
}
Wait-Host 'copies-2-held'
Assert-Waiting 'copies-2-held'

# 3. And over a restart of the service. A file by such a name that nothing names shows
#    that the new host has had both of its looks.
Wait-NoInstall 'copies-3-restart'
Set-Content -LiteralPath (Join-Path $folder 'TBM0A1B.tmp') -Value 'a copy that nothing pending names'
Restart-Service -Name Roomler -Force
Wait-Host 'copies-3-restart' 150
Assert-Waiting 'copies-3-restart'

# 4. An upgrade that fails, and right after it one that works, which leaves the copies
#    of before for the boot to delete.
Invoke-FailedUpgrade 'copies-4-failed' $n2 -1
$exit = Invoke-Run 'copies-4-worked' "/i `"$n2`" /qn /norestart"
if ($exit -ne 0) { throw "copies-4-worked: msiexec exited $exit, want 0" }
Assert-Mode 'copies-4-worked' $false '0.4.9302'
Wait-Host 'copies-4-worked'
if (-not (Get-Waiting)) { Write-Host 'copies-4-worked: no copy waits for the boot' }
$boot = Get-AfterBoot
if ($boot -ne 'the file at the path') { Add-Wrong "copies-4-worked: the boot would leave $boot" }

if ((Invoke-Run 'copies-9-uninstall' "/x `"$n2`" /qn") -notin 0, 3010) { throw 'copies-9-uninstall failed' }
Write-Copies 'copies-9-uninstall'
if ($wrong) { throw "#5131: $($wrong -join ' | ')" }
Write-Host 'OK: no copy of roomlerd.exe stays that nothing pending names, and one that waits for the boot does'
