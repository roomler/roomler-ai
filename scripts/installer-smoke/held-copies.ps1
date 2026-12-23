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
# What the service's host has said of them since $since, and when it started.
function Get-HostLog([datetime]$since) {
  Get-ChildItem "$env:ProgramData\roomler\roomler\service-logs" -Filter 'roomlerd-service.log*' -File -ErrorAction SilentlyContinue |
    Select-String -SimpleMatch 'copies that Windows Installer left', 'removed a copy of a file of ours', 'could not be removed', 'service started; preparing' |
    Where-Object { $_.Line -match '^(\d{4}-\d\d-\d\dT[\d:.]+Z)\s' -and [datetime]::Parse($Matches[1]).ToUniversalTime() -ge $since } |
    ForEach-Object { $_.Line.Trim() } | Sort-Object
}
# No removal before the host has seen the copy at two looks a minute apart, both with no
# install running: a host's first look comes after its start, and one that found an
# install running or cut off is followed by the next a minute later at the soonest.
function Assert-TwoLooks([string]$label, [string[]]$said) {
  $first = $null
  foreach ($line in $said) {
    $at = [datetime]::Parse(($line -split '\s')[0]).ToUniversalTime()
    if ($line -like '*service started; preparing*') { $first = $at }
    elseif ($line -like '*stay for now*') { $first = $at.AddSeconds(60) }
    elseif ($line -like '*removed a copy*') {
      $gap = if ($first) { ($at - $first).TotalSeconds } else { -1 }
      Write-Host ("{0}: removed {1:n1} s after the first look that can have counted, at the earliest" -f $label, $gap)
      if ($gap -lt 59.5) { Add-Wrong "${label}: removed after one look: $line" }
    }
  }
}
$start = [DateTime]::UtcNow
# Until no copy is left that nothing pending names. The host looks as it starts and a
# minute later, and once more where the install still ran at the first of the two.
function Wait-Host([string]$label, [int]$seconds = 210) {
  $had = Get-Left
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while ($clock.Elapsed.TotalSeconds -lt $seconds -and (Get-Left)) { Start-Sleep -Seconds 2 }
  $left = Get-Left
  Start-Sleep -Seconds 1
  Write-Copies $label
  $said = @(Get-HostLog $script:start)
  $said | ForEach-Object { Write-Host "${label}: the host: $($_ -replace '^(.{0,400}).*$', '$1')" }
  Assert-TwoLooks $label $said
  if ($had -and -not ($said -like '*removed a copy*')) { Add-Wrong "${label}: the host does not say that it removed a copy" }
  $script:start = [DateTime]::UtcNow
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
# The steps before this one may have left copies that wait for the boot. Each cell tells
# its own from them by the file id.
Wait-Host 'copies-0-first'

# 1. The program lets go before the rollback, so no copy waits for the boot: the new
#    release's is the only one. What the uninstall then leaves is not ours to assert:
#    the companion that the daemon has put there, and small files of Windows Installer's
#    own (TBD*.tmp) that the boot deletes.
Invoke-FailedUpgrade 'copies-1-let-go' $n2 -1
Assert-Mode 'copies-1-let-go' $false '0.4.9301'
Wait-Host 'copies-1-let-go'
if ((Invoke-Run 'copies-1-uninstall' "/x `"$n1`" /qn") -notin 0, 3010) { throw 'copies-1-uninstall failed' }
$stays = @(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue | ForEach-Object Name)
Write-Host "copies-1-uninstall: the folder is $(if (Test-Path -LiteralPath $folder) { "there, with: $($stays -join ', ')" } else { 'gone' })"
if (Get-Left) { Add-Wrong "copies-1-uninstall: a copy stays after the uninstall, for good: $(@(Get-Left | ForEach-Object Is) -join ', ')" }

# 2. The program holds the file to the end. The rollback then leaves the old release's
#    file for the boot, as copies that a pending rename names. Those stay.
Invoke-Msi '/i' $n1 (Join-Path $logDir 'copies-2-first.log') ''
$earlier = @(Get-Waiting | ForEach-Object Is)
Invoke-FailedUpgrade 'copies-2-held' $n2 0
Assert-Mode 'copies-2-held' $false '0.4.9301'
$waiting = @(Get-Waiting | ForEach-Object Is)
$pending = @(Get-Pending)
if (-not @($waiting | Where-Object { $_ -notin $earlier })) { throw 'copies-2-held: no copy of this run waits for the boot, so this cell cannot show that one stays' }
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

# 5. A run that is cut off in the middle, as by somebody who ends msiexec. Its record
#    stays, and the next run deals with it first, so until then the host removes nothing,
#    whatever is in the folder. A repair, because the product stays registered through it.
$underWay = "$env:SystemRoot\Installer\inprogressinstallinfo.ipi"
if (Test-Path -LiteralPath $underWay) { throw 'copies-5-cut-off: a run is on record before the cell starts, so it proves nothing' }
$before = @(Get-Copies | ForEach-Object Name)
$h = Start-Holder 'copies-5-cut-off' 0
$p = Start-Process -FilePath 'msiexec.exe' -PassThru -ArgumentList "/fa `"$n2`" /qn /norestart /l*v! `"$(Join-Path $logDir 'copies-5-cut-off.log')`""
$null = $p.Handle
$clock = [Diagnostics.Stopwatch]::StartNew()
while (-not $p.HasExited -and $clock.Elapsed.TotalSeconds -lt 120 -and -not (Get-ChildItem -LiteralPath $folder -Filter 'TBM*.tmp' | Where-Object { $_.Name -notin $before })) { Start-Sleep -Milliseconds 5 }
$cut = -not $p.HasExited
Get-Process -Name msiexec -ErrorAction SilentlyContinue | Stop-Process -Force
Stop-Holder $h
Wait-NoInstall 'copies-5-cut-off'
$there = Test-Path -LiteralPath $underWay
Write-Copies 'copies-5-cut-off'
Write-Host ("copies-5-cut-off: msiexec ended after {0:n1} s, {1}; its record is {2}; the service is {3}" -f $clock.Elapsed.TotalSeconds, $(if ($cut) { 'in the middle' } else { 'by itself' }), $(if ($there) { 'there' } else { 'not there' }), (Get-Service -Name Roomler).Status)
if (-not $cut -or -not $there) { throw 'copies-5-cut-off: no run was cut off, or it left no record, so this cell proves nothing' }
Set-Content -LiteralPath (Join-Path $folder 'TBM0C5D.tmp') -Value 'a copy that nothing pending names'
$since = [DateTime]::UtcNow
Restart-Service -Name Roomler -Force
Assert-Mode 'copies-5-cut-off' $false '0.4.9302'
Start-Sleep -Seconds 100
$said = @(Get-HostLog $since)
$said | ForEach-Object { Write-Host "copies-5-cut-off: the host: $_" }
if (@($said -like '*an install was cut off*').Count -ne 1) { Add-Wrong "copies-5-cut-off: the host's log says $(@($said -like '*an install was cut off*').Count) times that it waits for the next install, want once" }
if (-not (Test-Path -LiteralPath (Join-Path $folder 'TBM0C5D.tmp'))) { Add-Wrong 'copies-5-cut-off: the host removed a file while a run that was cut off is still on record' }
$exit = Invoke-Run 'copies-5-next-run' "/fa `"$n2`" /qn"
$there = Test-Path -LiteralPath $underWay
Write-Host "copies-5-next-run: exit $exit; the record is $(if ($there) { 'still there' } else { 'gone' })"
if ($exit -notin 0, 3010 -or $there) { throw "copies-5-next-run: the next run exited $exit and the record is $(if ($there) { 'still there' } else { 'gone' }), so the rest of this cell proves nothing" }
Assert-Mode 'copies-5-next-run' $false '0.4.9302'
Wait-Host 'copies-5-next-run'

if ((Invoke-Run 'copies-9-uninstall' "/x `"$n2`" /qn") -notin 0, 3010) { throw 'copies-9-uninstall failed' }
Write-Copies 'copies-9-uninstall'
if (Get-Left) { Add-Wrong "copies-9-uninstall: a copy stays after the uninstall, for good: $(@(Get-Left | ForEach-Object Is) -join ', ')" }
if ($wrong) { throw "#5131: $($wrong -join ' | ')" }
Write-Host 'OK: no copy of roomlerd.exe stays that nothing pending names, and one that waits for the boot does'
