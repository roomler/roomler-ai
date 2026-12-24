# #5122 - the update the fleet makes next: the newest published release, put in with
# SystemContext on and Restart Manager as Windows has it, updated to this build by
# its OWN updater, and this build to the one after it. The first of the two still
# lets Restart Manager shut down whoever has a file of ours open, the runner's own
# daemon among them (#3810), so this is the last thing its job does.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
# An uninstall under a hold left a delete of roomlerd.exe for the boot (cell 9).
$json = gh api "repos/$env:GITHUB_REPOSITORY/releases?per_page=60"
if ($LASTEXITCODE -ne 0) { throw 'gh api releases failed' }
# At or below this build, as in the main job: Windows Installer puts no older program
# over a newer one, so on a branch from before the last release the update would fail
# (2753, 1603), which no real update can ask for.
$built = [version](Get-MsiValue (Join-Path $out 'pm-7.msi') "SELECT Version FROM File WHERE File='roomlerdw_exe'")
$release = @(($json -join "`n" | ConvertFrom-Json) | Where-Object {
    $v = $null
    $_.tag_name -like 'agent-v*' -and -not $_.draft -and -not $_.prerelease -and
      [version]::TryParse(($_.tag_name -replace '^agent-v', '') + '.0', [ref]$v) -and $v -le $built
  } | Sort-Object { [datetime]$_.published_at } -Descending)[0]
if (-not $release) { throw "no published agent-v* release at or below this build's $built" }
$a = @($release.assets | Where-Object { $_.name -like '*-perMachine-*.msi' })
if ($a.Count -ne 1) { throw "$($release.tag_name): want one per-Machine MSI, found $($a.Count)" }
$released = Join-Path $out 'released.msi'
Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri $a[0].browser_download_url -OutFile $released
if (('sha256:' + (Get-FileHash -LiteralPath $released).Hash) -ine $a[0].digest) { throw "$($a[0].name): not the file its release names" }
Write-Host "this build is $built; the newest release at or below it: $($release.tag_name), $($a[0].name) (sha256 verified)"

$u6 = New-Release '0.4.9106' 'u6.msi'
$u7 = New-Release '0.4.9107' 'u7.msi'
Publish-Release $u6 '0.4.9106'
$server = Start-Process python -ArgumentList "`"$(Join-Path $env:RUNNER_TEMP 'smoke-feed.py')`"", "$port", "`"$feedDir`"" -PassThru -WindowStyle Hidden
# #5196 - this build's package stops the service before Windows Installer looks for files
# in use, whatever release the update comes from: neither of the two looks names anybody.
function Assert-StoppedFirst([string]$label) {
  $log = Get-Content -LiteralPath (Join-Path $logDir "$label.log")
  $log -match 'roomler_msi_ca: (stop|back):' | ForEach-Object { Write-Host "${label}: $($_ -replace '^.*?(roomler_msi_ca: )', '$1')" }
  if (-not ($log -match 'roomler_msi_ca: stop: the service is stopped')) { Add-Wrong "${label}: the service was not stopped first" }
  $named = @($log -match 'is being held in use by the following process')
  if ($named) { Add-Wrong "${label}: Windows Installer found $($named.Count) files in use" }
}
function Get-ShutDown([datetime]$since) {
  Start-Sleep -Milliseconds 1500   # the event log's own delay
  @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'Microsoft-Windows-RestartManager'; Id = 10002; StartTime = $since } -ErrorAction SilentlyContinue | ForEach-Object { $_.Message -replace '\s+', ' ' })
}
try {
  foreach ($i in 1..40) {
    try { $null = Invoke-WebRequest "$feed/releases" -TimeoutSec 5; break } catch { if ($i -eq 40) { throw "the feed does not answer: $($_.Exception.Message)" }; Start-Sleep -Milliseconds 500 }
  }
  Invoke-Msi '/i' $released (Join-Path $logDir 'fleet-0-released.log') 'ENABLE_SYSTEM_CONTEXT=1'
  Assert-Mode 'fleet-0-released' $true (Get-MsiValue $released "SELECT Value FROM Property WHERE Property='ProductVersion'")

  $since = Get-Date
  $r = Invoke-Update 'fleet-1-from-released'
  $shut = @(Get-ShutDown $since)
  Write-Host "fleet-1-from-released: Restart Manager shut down: $(if ($shut) { $shut -join '; ' } else { 'nobody' })"
  if ($r.Record.installer_exit_code -notin 0, 3010) { Add-Wrong "fleet-1-from-released: msiexec exited $($r.Record.installer_exit_code)" }
  # Which stop ended the service in it is the released package's business; 0.4.254
  # and older have no property, so there it is Restart Manager's.
  $has = Get-MsiValue $released "SELECT Value FROM Property WHERE Property='MSIRESTARTMANAGERCONTROL'"
  if (-not $has -and -not $shut) { throw 'fleet-1-from-released: Restart Manager shut nobody down, so this is not the update the fleet makes' }
  Assert-Mode 'fleet-1-from-released' $true '0.4.9106'
  Assert-StoppedFirst 'fleet-1-from-released'
  if ((Get-FileHash -LiteralPath $exe).Hash -ne $env:OUR_EXE_HASH) { Add-Wrong 'fleet-1-from-released: roomlerd.exe is not this build''s' }
  if ((Get-ServiceFile 'fleet-1-from-released') -ne 'roomlerd.exe') { Add-Wrong 'fleet-1-from-released: the service does not run the file at the path' }

  # And the one after it, from a release that has the change.
  Publish-Release $u7 '0.4.9107'
  $since = Get-Date
  $r = Invoke-Update 'fleet-2-the-next'
  $shut = @(Get-ShutDown $since)
  Write-Host "fleet-2-the-next: Restart Manager shut down: $(if ($shut) { $shut -join '; ' } else { 'nobody' })"
  if ($shut) { Add-Wrong "fleet-2-the-next: Restart Manager shut down: $($shut -join '; ')" }
  if ($r.Record.installer_exit_code -ne 0 -or $r.Stops -ne 1) { Add-Wrong "fleet-2-the-next: exit $($r.Record.installer_exit_code), our own stop $($r.Stops) times" }
  Assert-Mode 'fleet-2-the-next' $true '0.4.9107'
  Assert-StoppedFirst 'fleet-2-the-next'
  if ((Get-ServiceFile 'fleet-2-the-next') -ne 'roomlerd.exe') { Add-Wrong 'fleet-2-the-next: the service does not run the file at the path' }
} finally {
  Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
}
if ($wrong) { throw "#5122: $($wrong -join ' | ')" }
Write-Host 'OK: the released updater put this build in, and this build the next one'
