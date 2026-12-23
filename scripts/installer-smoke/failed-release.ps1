# #5125 - a release whose install fails on this device. The daemon's own updater
# tries it twice, an outage each time, and then leaves it alone: the check says why,
# starts no installer and does not touch the service. Somebody can still ask for
# exactly that release, and the next one installs by itself.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
$failures = @()
function Add-Failure([string]$what) { $script:failures += $what; Write-Host "::error title=#5125, a release that fails::$what" }
$held = "$env:ProgramData\roomler\roomler\updates\held-release.json"
function Show-Held([string]$label) {
  $text = if (Test-Path -LiteralPath $held) { (Get-Content -LiteralPath $held -Raw) -replace '\s+', ' ' } else { 'none' }
  Write-Host "${label}: the held release's record: $text"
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

$good = New-Release '0.4.9301' 'f1.msi'
$bad = New-Release '0.4.9302' 'f2.msi'
$next = New-Release '0.4.9303' 'f3.msi'
# The one step whose failure fails the install (Return="check"). It is for a mode this
# device is not in, so it and its rollback partner run here whatever the mode.
Set-RefusedStep $bad 'EnableSystemContext' 'enable-system-context'
Edit-Msi $bad @(foreach ($action in 'RollbackSystemContext', 'EnableSystemContext') {
  "UPDATE ``InstallExecuteSequence`` SET ``Condition``='NOT (REMOVE=""ALL"")' WHERE ``Action``='$action'"
})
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
  foreach ($n in 1, 2) {
    $r = Invoke-FailingUpdate "failed-3-check-$n"
    if ($r.Started) { Add-Failure "failed-3-check-${n}: the updater tried the release that failed here twice once more" }
    if ($r.NewProcess) { Add-Failure "failed-3-check-${n}: the check cost the service a restart" }
    if ($r.Said -notmatch '0\.4\.9302 is held back' -or $r.Said -match 'Up to date') { Add-Failure "failed-3-check-${n}: the check does not say why it did nothing: $($r.Said)" }
  }
  $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  try { $only = @(& $exe self-update --check-only 2>&1 | ForEach-Object { "$_" }) -join ' ' } finally { Remove-Item Env:ROOMLERD_UPDATE_URL }
  Write-Host "failed-3-check-only: $only"
  if ($only -notmatch '0\.4\.9302 is held back' -or $only -match 'Up to date|Update available') { Add-Failure "failed-3-check-only: the look alone does not say it: $only" }

  # 4. Somebody asks for it by name, as a push that pins it does. It fails again, and
  #    the checks after it leave it alone as before.
  $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  $before = Read-Record
  try { $said = @(& $exe self-update --retry-held 2>&1 | ForEach-Object { "$_" }) } finally { Remove-Item Env:ROOMLERD_UPDATE_URL }
  $said | ForEach-Object { Write-Host "failed-4-asked: $_" }
  if ($said -match 'Spawning') {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
      $r = Read-Record
      if ($r -and $r.started_unix -ne $before.started_unix -and $r.status -ne 'InProgress' -and -not (Get-Process -Name 'roomlerd-watch*' -ErrorAction SilentlyContinue)) { break }
      if ($clock.Elapsed.TotalSeconds -gt 200) { Save-InstallerEvidence 'failed-4-asked'; throw 'failed-4-asked: the watcher had not ended 200 s after the self-update' }
      Start-Sleep -Milliseconds 500
    }
    Show-Held 'failed-4-asked'
    Assert-Mode 'failed-4-asked' $false '0.4.9301'
    $r = Invoke-FailingUpdate 'failed-4-check'
    if ($r.Started) { Add-Failure 'failed-4-check: one try by name put the release back into the automatic checks' }
  } else { Add-Failure 'failed-4-asked: --retry-held did not install the held release' }

  # 5. The release after it.
  Publish-Release $next '0.4.9303'
  $r = Invoke-Update 'failed-5-next'
  Show-Held 'failed-5-next'
  if (-not $r.Started -or $r.Record.installer_exit_code -ne 0) { Add-Failure "failed-5-next: the newer release did not install: $($r.Said)" }
  else { Assert-Mode 'failed-5-next' $false '0.4.9303' }
  if (Test-Path -LiteralPath $held) { Add-Failure 'failed-5-next: the record of the older release is still there' }
} finally {
  Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
}
foreach ($m in $next, $good) {
  if ((Invoke-Run "failed-9-uninstall-$(Split-Path -LeafBase $m)" "/x `"$m`" /qn") -notin 0, 3010, 1605) { throw 'failed-9-uninstall failed' }
}
if ($failures) { throw "#5125: $($failures -join ' | ')" }
Write-Host 'OK: a release that fails to install is tried twice and then left alone, and the next one installs'
