# #5494 - the per-User package, started with administrator rights: a program that has the
# old roomlerd.exe open for a moment costs nobody the new one at the next start of Windows,
# and nobody is asked for a restart. The per-Machine package has had both since #4196 and
# #5216 (restart-question.ps1); here are the same two steps, with the rights of the person
# who started the package.
# Since #5367 an update moves the old files aside first. A program that comes as the old
# product is removed finds nothing of ours then; one that had the file open before the run
# keeps it at its path, and that is the case the two steps are for.
# Red and green are the same package, without and with the steps. Runs on a throwaway
# Windows runner, as an administrator, with no Roomler product installed.
# $Build: the per-user MSI under test.
param([string]$Build)
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "$env:SystemDrive\smoke-5494"
New-Item -ItemType Directory -Path $share -Force | Out-Null
if (-not $Build) {
  $found = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'fr133\branch-*-peruser.msi'))
  if ($found.Count -ne 1) { throw 'want the per-user MSI of the FR-133 step' }
  $Build = $found[0].FullName
}
$branch = $Build
$issue = '#5494, a file of the per-User package that is held for a moment'
. "$PSScriptRoot\per-user.ps1"
$exe = Join-Path $folder 'roomlerd.exe'
$logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'
$steps = $logs
. "$PSScriptRoot\asked-common.ps1"
$pending = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
$asFound = @{}
foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') { $asFound[$name] = (Get-Item $pending).GetValue($name) }
# Every cell starts with what the runner itself had waiting.
function Restore-Pending {
  foreach ($name in $asFound.Keys) {
    if ($null -ne $asFound[$name]) { Set-ItemProperty -LiteralPath $pending -Name $name -Value ([string[]]$asFound[$name]) -Type MultiString }
    else { Remove-ItemProperty -LiteralPath $pending -Name $name -ErrorAction SilentlyContinue }
  }
}

$n = 0
# The next release: as built, -Without the two steps, or with a DLL that has none of them.
function New-Next([switch]$Without, [switch]$NoEntry) {
  $script:n++
  $script:version = "0.4.96$('{0:d2}' -f $script:n)"
  New-Build $script:version "asked-$script:n.msi" @(
    if ($Without) { 'SpareInstalledFiles', 'DropNeedlessRestart' | ForEach-Object { "UPDATE ``InstallExecuteSequence`` SET ``Condition``='0' WHERE ``Action``='$_'" } }
    if ($NoEntry) { "UPDATE ``CustomAction`` SET ``Target``='NoSuchEntry' WHERE ``Source``='RoomlerMsiCa'" }
  )
}
$ours = ''
# What Windows lists as installed. The cells before this script (two-accounts.ps1) leave an
# upgrade that failed in it, and that is not these cells' matter.
function Get-Apps { @(Get-ItemProperty 'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue | Where-Object DisplayName -like 'Roomler*' | ForEach-Object DisplayVersion) }
$before = @(Get-Apps)
if ($before) { Write-Host "listed before the first cell: $($before -join ', ')" }
function Test-New([string]$label) {
  $is = if (Test-Path -LiteralPath $exe) { (Get-FileHash -LiteralPath $exe).Hash } else { 'no file' }
  if ($is -ne $ours) { Add-Wrong "${label}: roomlerd.exe at the path is $is, want $ours" }
  $apps = @(Get-Apps | Where-Object { $before -notcontains $_ })
  if ("$apps" -ne $script:version) { Add-Wrong "${label}: registered is '$apps', want $script:version alone" }
}
# The case itself: the file was open before the run, so it stayed at its path, and its delete
# was left to the next start. A run where a file moved to Config.Msi waits too asks for its
# restart rightly. One without the case is made again, six times in all.
# That program is there while the old version goes, and with windows Windows Installer asks to
# close it (Cancel, Retry, Ignore). That question is about a program that is really in the way,
# and it is no question for a restart. A silent run has none. Under /qb the new version's own
# session asks as well: only full windows hand it the setting that keeps it quiet.
$inTheWay = '\[(?=.*Retry)(?=.*Ignore).*\] .*should be closed before continuing.* -> Ignore$'
function Get-Questions($r, [string]$ui) {
  if ($ui -match '/q|/passive' -and $ui -notmatch '/qb') { return $r.Asked }
  $about = @($r.Asked -match $inTheWay)
  if ($about.Count -gt $(if ($ui -match '/qb') { 2 } else { 1 })) { Add-Wrong "$($r.Label): asked $($about.Count) times to close the other program" }
  @($r.Asked -notmatch $inTheWay)
}
$missed = 0
function Invoke-Moment([string]$label, [string]$ui, [switch]$Without) {
  while ($true) {
    Restore-Pending
    $r = Invoke-Asked "$label$(if ($script:missed) { "-again-$script:missed" })" "/i `"$(New-Next -Without:$Without)`" $ui".Trim() 'before'
    if ($r.Left -and -not $r.Aside) { break }
    $script:missed++
    Write-Host "::notice title=${issue}, a cell made again::$($r.Label): left to the next start: $($r.Left); moved aside: $($r.Aside -join ', '); exit $($r.Exit)"
    if ($script:missed -gt 6) { throw "${label}: the case did not come about, so this cell proves nothing" }
  }
  Test-New $r.Label
  $r
}

$policyWas = Enable-UserInstalls
Disable-RestartManager
try {
  $first = New-Next
  Invoke-Msi '/i' $first (Join-Path $logDir 'user-asked-0-first.log') ''
  $ours = (Get-FileHash -LiteralPath $exe).Hash
  Test-New 'user-asked-0-first'

  # 1. Nothing held.
  $r = Invoke-Asked 'user-asked-1-nothing-held' "/i `"$(New-Next)`""
  if ($r.Exit -ne 0 -or $r.Asked -or $r.New -or ($r.Step -join ' | ') -ne 'restart: Windows Installer asks for no restart') { Add-Wrong "$($r.Label): exit $($r.Exit), asked $($r.Asked.Count), $($r.New.Count) new entries; want 0, none, none and our step's line for it" }
  Test-New $r.Label

  # 2. A program that comes as the old product is removed: the old file is aside by then.
  foreach ($ui in '', '/qn /norestart') {
    $label = "user-asked-2-aside$(if ($ui) { '-silent' })"
    $r = Invoke-Asked $label "/i `"$(New-Next)`" $ui".Trim() 'moment'
    if (-not (Select-String -LiteralPath (Join-Path $logDir "$label.log") -Pattern 'roomler_msi_ca: aside: \d+ files moved aside, 0 could not be' -Quiet)) { throw "${label}: the old files were not moved aside, so this cell proves nothing" }
    if ($r.Exit -ne 0 -or $r.Asked -or $r.New -or $r.Left -or ($r.Step -join ' | ') -ne 'restart: Windows Installer asks for no restart') { Add-Wrong "${label}: exit $($r.Exit), asked: $($r.Asked -join ' | '), new entries: $($r.New -join '; '), left to the next start: $($r.Left); want 0, none, none and our step's line for it" }
    Test-New $label
  }

  # 3. Open before the run, without the two steps: the question, and a delete of the NEW file.
  # A silent run has /norestart, as the updater's has: this package has no rule of its own
  # for one that names no REBOOT, and such a run would restart this runner.
  foreach ($ui in '', '/qn /norestart') {
    $r = Invoke-Moment "user-asked-3-without$(if ($ui) { '-silent' })" $ui -Without
    if ($r.Exit -ne 3010 -or -not ($r.New -like "*$exe -> (delete)")) { throw "$($r.Label): exit $($r.Exit), new entries: $($r.New -join '; '): without the steps the delete of the new file is not there, so the cells below prove nothing" }
    $asked = @(Get-Questions $r $ui)
    if (-not $ui -and ($asked.Count -ne 1 -or $asked[0] -notmatch $question)) { throw "$($r.Label): asked: $($r.Asked -join ' | '): without the steps nobody is asked, so the cells below prove nothing" }
  }
  # And with them, however the package is started.
  $i = 0
  foreach ($ui in '', '/qb', '', '/qn /norestart', '/passive /norestart', '/qn /norestart') {
    $i++
    $r = Invoke-Moment "user-asked-3-with-$i" $ui
    if ($r.Exit -ne 0 -or @(Get-Questions $r $ui)) { Add-Wrong "$($r.Label) ($(if ($ui) { $ui } else { 'windows' })): exit $($r.Exit), asked: $($r.Asked -join ' | '); want 0 and no question for a restart" }
    if (-not $r.Dropped -or $r.New) { Add-Wrong "$($r.Label): our step took the delete out: $($r.Dropped); still waiting: $($r.New -join '; ')" }
    if (($r.Step -join ' | ') -ne $gone) { Add-Wrong "$($r.Label): our step says '$($r.Step -join ' | ')', want '$gone'" }
  }

  # 4. Held to the end: the new file waits for the next start, and Windows says so.
  Restore-Pending
  $r = Invoke-Asked 'user-asked-4-held' "/i `"$(New-Next)`"" 'now'
  $asked = @(Get-Questions $r '')
  $copy = @($r.New | Where-Object { $_ -like "* -> *$exe" })
  if ($r.Exit -ne 3010 -or $asked.Count -ne 1 -or $asked[0] -notmatch $question -or $copy.Count -ne 1) { Add-Wrong "$($r.Label): exit $($r.Exit), asked: $($r.Asked -join ' | '), new entries: $($r.New -join '; '); want 3010, one question for a restart, and one copy that goes onto the path" }
  if ("$($r.Step)" -notmatch '^restart: \d+ files? waits? for the next start \(.*roomlerd\.exe') { Add-Wrong "$($r.Label): our step does not name roomlerd.exe: $($r.Step -join ' | ')" }

  # 5. A repair and an uninstall. A repair has the steps; an uninstall has not.
  $last = Join-Path $share "asked-$n.msi"
  $r = Invoke-Asked 'user-asked-5-repair' "/fa `"$last`" /qn /norestart"
  if ($r.Exit -ne 0 -or $r.Step.Count -ne 1) { Add-Wrong "$($r.Label): exit $($r.Exit), our step's lines: $($r.Step -join ' | '); want 0 and one" }
  Test-New $r.Label
  $r = Invoke-Asked 'user-asked-6-uninstall' "/x `"$last`" /qn /norestart"
  if ($r.Exit -ne 0 -or $r.Step -or (Test-Path -LiteralPath $exe)) { Add-Wrong "$($r.Label): exit $($r.Exit), our step's lines: $($r.Step -join ' | '), roomlerd.exe there: $(Test-Path -LiteralPath $exe); want 0, none and no file" }
  Restore-Pending

  # 6. A DLL that cannot do it stops nobody's update, and asks nobody.
  Invoke-Msi '/i' (New-Next) (Join-Path $logDir 'user-asked-7-first.log') ''
  $r = Invoke-Asked 'user-asked-7-no-entry' "/i `"$(New-Next -NoEntry)`""
  if ($r.Exit -ne 0 -or $r.Asked) { Add-Wrong "$($r.Label): exit $($r.Exit), asked: $($r.Asked -join ' | '); want 0 and nothing asked" }
  Test-New $r.Label
  Invoke-Msi '/x' (Join-Path $share "asked-$n.msi") (Join-Path $logDir 'user-asked-7-gone.log') ''

  # 7. A person who is no administrator: Windows refuses our step the list. It says so, and
  #    the update goes through.
  Invoke-Cell 'an account that is no administrator' {
    $who = New-One 'smoke-5494'
    $old = New-Next; $next = New-Next
    Install-First $who 'user-asked-8-first' $old $ours.Substring(0, 12)
    $list = @(Get-AllPending)
    $null = Update $who 'user-asked-8-update' $next $ours.Substring(0, 12)
    $lines = @(Get-Content -LiteralPath "$theirLogs\user-asked-8-update.log" | Where-Object { $_ -match 'roomler_msi_ca: ' } | ForEach-Object { $_ -replace '^.*?roomler_msi_ca: ', '' })
    $lines | ForEach-Object { Write-Host "user-asked-8-update: our steps: $_" }
    if ($lines -notcontains 'spare: opening the Session Manager key failed (error 5); nothing spared') { Add-Wrong 'user-asked-8-update: our step does not say that Windows refused it the list' }
    if ($lines -notcontains 'restart: Windows Installer asks for no restart') { Add-Wrong 'user-asked-8-update: our last step did not run' }
    if (Compare-Object $list @(Get-AllPending)) { Add-Wrong 'user-asked-8-update: the list of the next start changed' }
  }
} finally {
  Restore-Pending
  Restore-UserInstalls $policyWas
}
if ($wrong) { Write-Host "$($wrong.Count) wrong"; exit 1 }
Write-Host "OK: the per-User package takes back the delete of its new roomlerd.exe and the restart for it ($missed cells made again)"
