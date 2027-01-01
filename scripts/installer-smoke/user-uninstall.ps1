# #5633, #5631 - an uninstall and a repair of the per-user package while Roomler runs, on an
# account that is no administrator and has a session of its own.
#   An uninstall with basic windows, which the list of apps in Windows makes, asks the person
#   nothing about Roomler's own programs, and has stopped nothing where it is cancelled.
#   A repair replaces the files that the daemon runs from, and the daemon runs again.
# The controls are the same package with one step taken out: there Windows asks, and there
# the repair ends 1603. Without them the cells behind them prove nothing.
#
# Runs on a throwaway Windows runner, as an administrator, with no Roomler product installed,
# and with Restart Manager as Windows has it. $Build: the per-user MSI under test. $Rounds:
# how often the cells behind the controls are run. For a lab: $Only, the cells to run, by
# their names and with a comma between them, and $Drop, the step to leave out.
param([string]$Build, [int]$Rounds = 1, [string]$Only = '', [string]$Drop = '')
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "$env:SystemDrive\smoke-5633"
New-Item -ItemType Directory -Path $share -Force | Out-Null
icacls $share /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
if (-not $Build) {
  $found = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'fr133\branch-*-peruser.msi'))
  if ($found.Count -ne 1) { throw 'want the per-user MSI of the FR-133 step' }
  $Build = $found[0].FullName
}
$branch = $Build
$issue = '#5633, #5631, an uninstall and a repair while Roomler runs'
. "$PSScriptRoot\per-user.ps1"
. "$PSScriptRoot\signed-in.ps1"
# The person at the screen ($helper), who writes down every question and answers it. In the
# account's own session, which is why it is not started by asked-common.ps1's own road.
$exe = $null; $logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'; $steps = $null
. "$PSScriptRoot\asked-common.ps1"
Copy-Item -LiteralPath $helper -Destination "$share\smoke-asked.exe" -Force

function Get-Without([string]$action) { "DELETE FROM ``InstallExecuteSequence`` WHERE ``Action``='$action'" }
# The package under test without one of its steps: the cell that is there for it goes red.
$drops = @(if ($Drop) { Get-Without $Drop })
function Test-Wanted([string]$cell) { -not $Only -or ($Only -split ',') -contains $cell }
function Get-At([string]$action) { [int](Get-MsiValue $branch "SELECT ``Sequence`` FROM ``InstallExecuteSequence`` WHERE ``Action``='$action'") }
# A package whose uninstall ends in the moment in which its files are hidden: as a person who
# presses Cancel does (our DLL's one step that ends a run so), or with an error.
function New-Ending([string]$version, [string]$name, [string]$how) {
  $at = Get-At 'InstallValidate'
  $behind = 'ShowFilesAfterLook', 'ListInstalledFiles', 'PlanSweep'
  if ($at + 5 + $behind.Count -ge (Get-At 'InstallInitialize')) { throw 'there is no room behind InstallValidate' }
  New-Build $version $name ($drops + @(
      "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('SmokeSays', 51, 'RoomlerHeldFiles', 'smoke')"
      if ($how -eq 'cancel') { "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('SmokeEnds', 1, 'RoomlerMsiCa', 'StopOverAHeldFile')" }
      else { "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Target``) VALUES ('SmokeEnds', 19, 'smoke')" }
      "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('SmokeSays', 'REMOVE=""ALL""', $($at + 1))"
      "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('SmokeEnds', 'REMOVE=""ALL""', $($at + 2))"
      for ($i = 0; $i -lt $behind.Count; $i++) { "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=$($at + 3 + $i) WHERE ``Action``='$($behind[$i])'" }
    ))
}

# --- one account, and what runs there ---
# One for all cells, and a new one after a cell that went wrong or leaves something behind.
$script:one = $null
function Get-One {
  if ($script:one -and $script:wrongAt -eq $wrong.Count) { return $script:one }
  Close-One
  $script:wrongAt = $wrong.Count
  $script:me = $script:one = New-SignedIn "smoke-5633-$script:cell"
  $script:folder = "$($script:one.Home)\AppData\Local\Programs\Roomler"
  $null = Invoke-Person $script:one "one-$script:cell-config" @'
$c = "$env:APPDATA\roomler\roomler\config"; New-Item -ItemType Directory -Force $c | Out-Null; $none = '0' * 24
'server_url = "http://localhost:9"', 'agent_token = "smoke"', "agent_id = `"$none`"", "tenant_id = `"$none`"", 'machine_id = "smoke"', 'machine_name = "smoke"', 'auto_update = false' | Set-Content -Encoding ascii "$c\config.toml"
'@
  $script:one
}
function Close-One {
  if (-not $script:one) { return }
  Get-CimInstance Win32_Process -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$folder\*" } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  Close-Session $script:one
  $script:people += $script:one
  Remove-People
  $script:one = $null
}
# The daemon that the account's own task started, up for 5 s. Without it the cell proves nothing.
function Wait-Theirs([string]$label, [int]$seconds = 150) {
  $clock = [Diagnostics.Stopwatch]::StartNew(); $steady = 0; $last = $null; $started = $false
  while ($clock.Elapsed.TotalSeconds -lt $seconds) {
    $up = @(Get-Daemon)
    # The task starts by itself within a minute of an install. Here it need not take that long.
    if (-not $up -and -not $started -and $clock.Elapsed.TotalSeconds -gt 15) {
      $started = $true
      Start-ScheduledTask -TaskName "Roomler-$($me.Sid)" -ErrorAction SilentlyContinue
    }
    if ($up.Count -eq 1 -and $last -eq $up[0].ProcessId) { $steady++; if ($steady -ge 5) { return $up[0] } } else { $steady = 0 }
    $last = if ($up.Count -eq 1) { $up[0].ProcessId }
    Start-Sleep -Seconds 1
  }
  throw "${label}: no daemon runs: this cell proves nothing"
}
function Test-Same([string]$label, $was) {
  $now = @(Get-Daemon)
  if ($now.Count -ne 1 -or $now[0].ProcessId -ne $was.ProcessId -or $now[0].CreationDate -ne $was.CreationDate) { Add-Wrong "${label}: the daemon that ran before does not run on" }
}
# One run of the installer in that session with a person at its screen: what was asked, and
# how long it took. $how is the command line of msiexec, or the road that Windows' own list of
# apps takes: no msiexec of the person's, basic windows inside the program that has the list.
function Invoke-Seen($who, [string]$label, [string]$how) {
  $log = "$theirLogs\$label.log"; $said = "$theirLogs\$label.asked.txt"; $flag = "$theirLogs\$label.person"
  $list = $how -match '^list (\{.*\})$'
  $code = if ($list) { $Matches[1] }
  $null = Start-There $who "Start-Process '$share\smoke-asked.exe' -ArgumentList 'person `"$said`" `"$flag`" $(if ($list) { 'powershell' } else { 'msiexec' })'"
  foreach ($i in 1..100) { if (Test-Path -LiteralPath $flag) { break }; Start-Sleep -Milliseconds 100 }
  if (-not (Test-Path -LiteralPath $flag)) { throw "${label}: nobody is at the screen: this cell proves nothing" }
  $command = if ($list) { @"
`$wi = New-Object -ComObject WindowsInstaller.Installer
function Call([string]`$name, [object[]]`$with, [string]`$kind = 'InvokeMethod') { [void]`$wi.GetType().InvokeMember(`$name, `$kind, `$null, `$wi, `$with) }
Call 'UILevel' @(3) 'SetProperty'
Call 'EnableLog' @('voicewarmupx', '$log')
try { Call 'ConfigureProduct' @('$code', 0, 2); 'EXIT 0' } catch { "said: `$(`$_.Exception.InnerException.Message)"; 'EXIT 1603' }
"@ } else { "`$p = Start-Process msiexec.exe -ArgumentList '$how /norestart /l*v `"$log`"' -PassThru; `$null = `$p.Handle; `$p.WaitForExit(); `"EXIT `$(`$p.ExitCode)`"" }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  try { $state = Invoke-Person $who $label $command } finally {
    Set-Content -LiteralPath "$flag.stop" -Value 'stop'
    Start-Sleep -Milliseconds 500
  }
  $asked = @(Get-Content -LiteralPath $said)
  $state | Add-Member Asked $asked
  Select-String -LiteralPath $log -SimpleMatch 'roomler_msi_ca: hide:', 'roomler_msi_ca: aside:', 'roomler_msi_ca: look:' -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  $label | $($_.Line -replace '^.*?roomler_msi_ca: ', '')" }
  Write-Host "${label}: exit $($state.Exit) after $([int]$clock.Elapsed.TotalSeconds) s; asked: $(if ($asked) { $asked -join ' | ' } else { 'nothing' })"
  $state
}
function Test-Quiet([string]$label, $state) {
  if ($state.Asked) { Add-Wrong "${label}: the person was asked: $($state.Asked -join ' | ')" }
}
function Get-Code([string]$msi) { Get-MsiValue $msi "SELECT ``Value`` FROM ``Property`` WHERE ``Property``='ProductCode'" }
# An uninstall that went through. The daemon is gone with it.
function Test-Out([string]$label, $state) {
  Test-Gone $label $state
  if (Get-Daemon) { Add-Wrong "${label}: the daemon runs on" }
}
# Every file of the package, by its content.
$sums = "Get-ChildItem `"`$env:LOCALAPPDATA\Programs\Roomler`" -File | Sort-Object Name | ForEach-Object { `"SUM `$(`$_.Name) `$((Get-FileHash -LiteralPath `$_.FullName).Hash)`" }"
function Get-Sums($who, [string]$label) {
  $all = @((Invoke-As $who $label $sums).Text -split "`r?`n" | Where-Object { $_ -match '^SUM (\S+) ' -and $package -contains $Matches[1] })
  $all -join "`n"
}

$policyWas = Enable-UserInstalls
Enable-SignIn
$new = New-Build '0.4.9701' 'new.msi' $drops
$asks = New-Build '0.4.9702' 'asks.msi' @(Get-Without 'HideFilesFromLook')
$meets = New-Build '0.4.9703' 'meets.msi' @(Get-Without 'MoveFilesAside')
$cancels = New-Ending '0.4.9704' 'cancels.msi' 'cancel'
$breaks = New-Ending '0.4.9705' 'breaks.msi' 'error'
# Its uninstall and its repair fail at the last step before the commit, as in two-accounts.ps1.
$step = New-FailingBuild '0.4.9706' 'step.msi'
$stays = New-Build '0.4.9706' 'stays.msi' ($drops + @(
    "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('SmokeFails', $([int](Get-MsiValue $step "SELECT ``Type`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")), '$(Get-MsiValue $step "SELECT ``Source`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")', 'no-such-verb')",
    "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('SmokeFails', 'REINSTALL OR (REMOVE=""ALL"" AND NOT UPGRADINGPRODUCTCODE)', $((Get-At 'InstallFinalize') - 1))"
  ))
# This cell's package, installed, whole, and its daemon up.
function Start-Cell([string]$tag, [string]$msi) {
  $who = Get-One
  $state = Invoke-TheirMsi $who "$tag-1" '/i' $msi ''
  if ($state.Exit -ne 0 -or -not $state.Sum) { throw "$tag-1: exited $($state.Exit): this cell proves nothing" }
  $script:sum = $state.Sum
  if (-not $wantValues[$sum]) { $wantValues[$sum] = @($state.Values) }
  $who, (Wait-Theirs "$tag-1")
}
try {
  foreach ($road in @('line', 'by its command line', "/x $(Get-Code $asks) /qb"), @('list', "by the road of Windows' list of apps", "list $(Get-Code $asks)")) {
    $tag, $what, $how = $road
    if (-not (Test-Wanted $tag)) { continue }
    Invoke-Cell "the control: without the step that hides our files an uninstall $what asks to close Roomler" {
      $who, $was = Start-Cell "asks-$tag" $asks
      $state = Invoke-Seen $who "asks-$tag-2-out" $how
      if ($state.Folder) { $script:wrongAt = -1 }
      if (-not ($state.Asked -match 'Roomler|roomlerd')) { throw "asks-$tag-2-out: nobody was asked about Roomler: the cells behind this one prove nothing" }
    }
  }
  if (Test-Wanted 'repair') { Invoke-Cell 'the control: without the step that moves our files aside a repair ends 1603' {
    $who, $was = Start-Cell 'meets' $meets
    $state = Invoke-TheirMsi $who 'meets-2-repair' '/f' $meets ''
    $script:wrongAt = -1
    if ($state.Exit -ne 1603) { throw "meets-2-repair: exited $($state.Exit), want 1603: the cells behind this one prove nothing" }
  } }
  foreach ($round in 1..$Rounds) {
    $r = "r$round"
    foreach ($road in @('line', 'with basic windows, by its command line', "/x $(Get-Code $new) /qb"), @('list', "by the road of Windows' list of apps", "list $(Get-Code $new)")) {
      $tag, $what, $how = $road
      if (-not (Test-Wanted $tag)) { continue }
      Invoke-Cell "an uninstall $what, while Roomler runs, asks nothing ($r)" {
        $who, $was = Start-Cell "$r-$tag" $new
        $state = Invoke-Seen $who "$r-$tag-2-out" $how
        Test-Quiet "$r-$tag-2-out" $state
        Test-Out "$r-$tag-2-out" $state
      }
    }
    foreach ($end in @('cancel', 'is cancelled', $cancels, 1602), @('error', 'fails', $breaks, 1603)) {
      $tag, $what, $msi, $code = $end
      if (-not (Test-Wanted $tag)) { continue }
      Invoke-Cell "an uninstall that $what while our files are hidden has taken nothing, and the daemon runs on ($r)" {
        $who, $was = Start-Cell "$r-$tag" $msi
        $state = Invoke-Seen $who "$r-$tag-2-out" "/x $(Get-Code $msi) /qb"
        if ($state.Exit -ne $code) { throw "$r-$tag-2-out: exited $($state.Exit), want ${code}: this cell proves nothing" }
        if ($Drop -ne 'HideFilesFromLook' -and -not (Select-String -LiteralPath "$theirLogs\$r-$tag-2-out.log" -SimpleMatch 'are out of Windows Installer' -Quiet)) { throw "$r-$tag-2-out: nothing was hidden: this cell proves nothing" }
        Test-Whole "$r-$tag-2-out" $state $sum
        Test-NothingAside "$r-$tag-2-out" $state
        Test-Same "$r-$tag-2-out" $was
        # Every uninstall of that package ends so: a new account for the next cell.
        $script:wrongAt = -1
      }
    }
    if (Test-Wanted 'fails') { Invoke-Cell "a repair and an uninstall that fail at their last step have changed nothing, and the daemon runs again ($r)" {
      $who, $was = Start-Cell "$r-fails" $stays
      foreach ($run in @('2-repair', '/f', '/qn'), @('3-out', '/x', '/qb')) {
        $label = "$r-fails-$($run[0])"
        $state = Invoke-Seen $who $label "$($run[1]) $(Get-Code $stays) $($run[2])"
        $script:wrongAt = -1
        if ($state.Exit -ne 1603) { throw "${label}: exited $($state.Exit), want 1603: this cell proves nothing" }
        # That it failed, Windows Installer says in a window of its own. That is no question.
        if ($state.Asked -match 'should be closed') { Add-Wrong "${label}: the person was asked: $($state.Asked -join ' | ')" }
        Test-Whole $label $state $sum
        Test-NothingAside $label $state
        Test-Daemon $label $was
        $was = Wait-Theirs $label
      }
    } }
    if (Test-Wanted 'repair') { Invoke-Cell "a repair while Roomler runs: every file is the package's own, and the daemon runs again ($r)" {
      $who, $was = Start-Cell "$r-repair" $new
      $want = Get-Sums $who "$r-repair-2-sums"
      if (@($want -split "`n").Count -ne $package.Count) { throw "$r-repair-2-sums: want $($package.Count) files: this cell proves nothing" }
      $null = Invoke-Person $who "$r-repair-3-damage" 'Remove-Item -LiteralPath "$env:LOCALAPPDATA\Programs\Roomler\wintun.dll"; Set-Content -LiteralPath "$env:LOCALAPPDATA\Programs\Roomler\README.txt" -Value damaged'
      foreach ($ui in @('4-silent', '/qn'), @('5-windows', '/qb')) {
        $label = "$r-repair-$($ui[0])"
        $state = Invoke-Seen $who $label "/f $(Get-Code $new) $($ui[1])"
        if ($state.Exit -ne 0) { Add-Wrong "${label}: exited $($state.Exit), want 0" }
        Test-Quiet $label $state
        Test-Whole $label $state $sum
        Test-NothingAside $label $state
        if ((Get-Sums $who "$label-sums") -ne $want) { Add-Wrong "${label}: a file is not the package's own" }
        if ($state.Exit -ne 0) { throw "${label}: the repair did not go through: what comes behind it proves nothing" }
        Test-Daemon $label $was
        $was = Wait-Theirs $label
      }
      # The same version once more is no repair: nothing is replaced, and nothing has to stop.
      $state = Invoke-TheirMsi $who "$r-repair-6-again" '/i' $new ''
      if ($state.Exit -ne 0) { Add-Wrong "$r-repair-6-again: exited $($state.Exit), want 0" }
      Test-Whole "$r-repair-6-again" $state $sum
      $null = Wait-Theirs "$r-repair-6-again"
      $state = Invoke-Seen $who "$r-repair-7-out" "/x $(Get-Code $new) /qb"
      Test-Quiet "$r-repair-7-out" $state
      Test-Out "$r-repair-7-out" $state
    } }
  }
} finally {
  Close-One
  Restore-UserInstalls $policyWas
  Copy-Item -LiteralPath $theirLogs -Destination (Join-Path $logDir 'user-uninstall') -Recurse -Force -ErrorAction SilentlyContinue
}
Complete-Cells 'an uninstall asks nobody to close Roomler, and a repair goes through while it runs'
