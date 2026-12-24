# #5125 - a release whose install fails on this device. The daemon's own updater
# tries it twice, an outage each time, and then leaves it alone: the check says why,
# starts no installer and does not touch the service. A newer release that fails once
# and is pulled again changes nothing about it, nor does the same version published a
# second time. Somebody can still ask for exactly that release, and the next one
# installs by itself.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
$failures = @()
function Add-Failure([string]$what) { $script:failures += $what; Write-Host "::error title=#5125, a release that fails::$what" }
$held = "$env:ProgramData\roomler\roomler\updates\held-release.json"
function Show-Held([string]$label) {
  $text = if (Test-Path -LiteralPath $held) { (Get-Content -LiteralPath $held -Raw) -replace '\s+', ' ' } else { 'none' }
  Write-Host "${label}: the held releases' record: $text"
}
# What the record says of each release, as "version tries", the newest first.
function Get-Held {
  if (-not (Test-Path -LiteralPath $held)) { return 'none' }
  (((Get-Content -LiteralPath $held -Raw) | ConvertFrom-Json).releases | ForEach-Object { "$($_.version) $($_.tries)" }) -join ', '
}
function Assert-Held([string]$label, [string]$want) {
  $has = Get-Held
  if ($has -ne $want) { Add-Failure "${label}: the record knows '$has', want '$want'" }
}
# Who can open the record and its folder: SYSTEM and administrators, and nobody else.
function Assert-Closed([string]$label) {
  foreach ($path in $held, (Split-Path $held)) {
    $who = ((Get-Acl -LiteralPath $path).Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique) -join ', '
    Write-Host "${label}: $path is open to $who"
    if ($who -ne 'S-1-5-18, S-1-5-32-544') { Add-Failure "${label}: $path is open to $who, want SYSTEM and administrators alone" }
  }
}
# One check with the newest release failing in its EnableSystemContext: the installer
# has to run, fail and be rolled back, or the cells after it prove nothing.
function Invoke-FailingUpdate([string]$label) {
  $r = Invoke-Update $label
  Show-Held $label
  if ($r.Started) {
    if ($r.Record.installer_exit_code -ne 1603 -or $r.Record.status -ne 'InstallerFailed') { throw "${label}: the install ended $($r.Record.installer_exit_code), $($r.Record.status), want 1603, InstallerFailed, or this cell proves nothing" }
    Assert-Mode $label $false '0.4.9301'
  }
  $r
}
# The next check, with 0.4.9302 the newest release again: it stays as it is.
function Assert-LeftAlone([string]$label) {
  $r = Invoke-FailingUpdate $label
  if ($r.Started) { Add-Failure "${label}: the updater tried the release that failed here twice once more" }
  if ($r.NewProcess) { Add-Failure "${label}: the check cost the service a restart" }
  if ($r.Said -notmatch '0\.4\.9302 is held back' -or $r.Said -match 'Up to date') { Add-Failure "${label}: the check does not say why it did nothing: $($r.Said)" }
}
# Somebody at the device asks for the held release, to the end of its install, if there
# is one.
function Invoke-Asked([string]$label) {
  $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  $before = Read-Record
  try { $said = @(& $exe self-update --retry-held 2>&1 | ForEach-Object { "$_" }) } finally { Remove-Item Env:ROOMLERD_UPDATE_URL }
  $said | ForEach-Object { Write-Host "${label}: $_" }
  if (-not ($said -match 'Spawning')) { Add-Failure "${label}: --retry-held did not install the held release"; return $null }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while ($true) {
    $r = Read-Record
    if ($r -and $r.started_unix -ne $before.started_unix -and $r.status -ne 'InProgress' -and -not (Get-Process -Name 'roomlerd-watch*' -ErrorAction SilentlyContinue)) { break }
    if ($clock.Elapsed.TotalSeconds -gt 200) { Save-InstallerEvidence $label; throw "${label}: the watcher had not ended 200 s after the self-update" }
    Start-Sleep -Milliseconds 500
  }
  Show-Held $label
  $r
}

$good = New-Release '0.4.9301' 'f1.msi'
$bad = New-Release '0.4.9302' 'f2.msi'
$badToo = New-Release '0.4.9303' 'f3.msi'
$mended = New-Release '0.4.9302' 'f2-again.msi'
$next = New-Release '0.4.9304' 'f4.msi'
# The one step whose failure fails the install (Return="check"). It is for a mode this
# device is not in, so it and its rollback partner run here whatever the mode.
foreach ($msi in $bad, $badToo) {
  Set-RefusedStep $msi 'EnableSystemContext' 'enable-system-context'
  Edit-Msi $msi @(foreach ($action in 'RollbackSystemContext', 'EnableSystemContext') {
    "UPDATE ``InstallExecuteSequence`` SET ``Condition``='NOT (REMOVE=""ALL"")' WHERE ``Action``='$action'"
  })
}
$in = $good
Remove-Item -LiteralPath $held -Force -ErrorAction SilentlyContinue
Invoke-Msi '/i' $good (Join-Path $logDir 'failed-0-first.log') ''
Assert-Mode 'failed-0-first' $false '0.4.9301'
Publish-Release $bad '0.4.9302'
$server = Start-Process python -ArgumentList "`"$(Join-Path $env:RUNNER_TEMP 'smoke-feed.py')`"", "$port", "`"$feedDir`"" -PassThru -WindowStyle Hidden
try {
  foreach ($i in 1..40) {
    try { $null = Invoke-WebRequest "$feed/releases" -TimeoutSec 5; break } catch { if ($i -eq 40) { throw "the feed does not answer: $($_.Exception.Message)" }; Start-Sleep -Milliseconds 500 }
  }

  # 1 and 2. The two tries it gets.
  foreach ($n in 1, 2) {
    $r = Invoke-FailingUpdate "failed-$n-try"
    if (-not $r.Started) { throw "failed-$n-try: the updater left the release alone at try $n, so the cells after it prove nothing" }
  }

  # 3. The next two checks, 4 h apart on a device.
  foreach ($n in 1, 2) { Assert-LeftAlone "failed-3-check-$n" }
  Assert-Held 'failed-3-check-2' '0.4.9302 2'
  Assert-Closed 'failed-3-check-2'
  $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  try { $only = @(& $exe self-update --check-only 2>&1 | ForEach-Object { "$_" }) -join ' ' } finally { Remove-Item Env:ROOMLERD_UPDATE_URL }
  Write-Host "failed-3-check-only: $only"
  if ($only -notmatch '0\.4\.9302 is held back' -or $only -match 'Up to date|Update available') { Add-Failure "failed-3-check-only: the look alone does not say it: $only" }

  # 4. Somebody asks for it by name, as a push that pins it does. It fails again, and
  #    the checks after it leave it alone as before.
  $r = Invoke-Asked 'failed-4-asked'
  if ($r) {
    Assert-Mode 'failed-4-asked' $false '0.4.9301'
    Assert-LeftAlone 'failed-4-check'
  }
  Assert-Held 'failed-4-check' '0.4.9302 3'

  # 5. A newer release comes out, fails here once and is pulled again: 0.4.9302 is the
  #    newest once more, and none of its tries come back.
  Publish-Release $badToo '0.4.9303'
  $r = Invoke-FailingUpdate 'failed-5-newer'
  if (-not $r.Started) { throw 'failed-5-newer: the updater left the newer release alone, so the check after it proves nothing' }
  Publish-Release $bad '0.4.9302'
  Assert-LeftAlone 'failed-5-pulled'
  Assert-Held 'failed-5-pulled' '0.4.9303 1, 0.4.9302 3'

  # 6. The same version again, now with a package that installs. A check goes by the
  #    version, so it leaves this one alone too. Asked for, it installs, and that ends
  #    its record and no other.
  Publish-Release $mended '0.4.9302'
  Assert-LeftAlone 'failed-6-again'
  $r = Invoke-Asked 'failed-6-asked'
  if ($r) {
    if ($r.installer_exit_code -ne 0) { Add-Failure "failed-6-asked: the install ended $($r.installer_exit_code), $($r.status), want 0" }
    else { $in = $mended; Assert-Mode 'failed-6-asked' $false '0.4.9302' }
  }
  Assert-Held 'failed-6-asked' '0.4.9303 1'

  # 7. The release after them.
  Publish-Release $next '0.4.9304'
  $r = Invoke-Update 'failed-7-next'
  Show-Held 'failed-7-next'
  if (-not $r.Started -or $r.Record.installer_exit_code -ne 0) { Add-Failure "failed-7-next: the newer release did not install: $($r.Said)" }
  else { $in = $next; Assert-Mode 'failed-7-next' $false '0.4.9304' }
  if (Test-Path -LiteralPath $held) { Add-Failure 'failed-7-next: the record of the older releases is still there' }
} finally {
  Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
}
if ((Invoke-Run 'failed-9-uninstall' "/x `"$in`" /qn") -notin 0, 3010) { Add-Failure 'failed-9-uninstall failed' }
if ($failures) { throw "#5125: $($failures -join ' | ')" }
Write-Host 'OK: a release that fails to install is tried twice and then left alone, also after a newer one failed and was pulled; asked for, it installs, and so does the next one'
