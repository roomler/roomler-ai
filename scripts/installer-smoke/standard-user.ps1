# #3331 - a per-user install by an account that is no administrator. Windows lists it
# in Apps under HKLM, where every account sees it, and three readers took that hive
# for the flavour: install.ps1 -Uninstall sent its owner to an administrator and left
# the product, the task and the daemon; its last lines after an install found no
# entry; and roomlerd's own look found no version.
#
# Two accounts of this file's own, neither an administrator. Runs on a throwaway
# Windows runner, as an administrator, after the step that builds and downloads the
# MSIs (FR-133), and leaves no Roomler product behind.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
. $env:INSTALLER_RUN
$logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'
$built = Join-Path $env:RUNNER_TEMP 'fr133'
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#3331, a per-user install by a standard user::$what" }

# What both accounts read: the script, this build's roomlerd.exe, this branch's
# per-user MSI, and the oldest released one of the step before, which has the name
# every MSI had before FR-133 P1 and is older than the program that looks for it.
$share = Join-Path $env:PUBLIC 'smoke-3331'
New-Item -ItemType Directory -Path "$share\www\api\agent\installer\peruser" -Force | Out-Null
Copy-Item -Path scripts\install.ps1, target\release\roomlerd.exe -Destination $share
$old = Get-ChildItem (Join-Path $built 'agent-v*-pu.msi') | Sort-Object { [version]($_.Name -replace '^agent-v|-pu\.msi$', '') } | Select-Object -First 1
$new = @(Get-ChildItem (Join-Path $built 'branch-*-peruser.msi'))
$machine = @(Get-ChildItem (Join-Path $built 'branch-*-permachine.msi'))
if (-not $old -or $new.Count -ne 1 -or $machine.Count -ne 1) { throw "want the MSIs of the step before in $built" }
$oldVersion = $old.Name -replace '^agent-v|-pu\.msi$', ''
Copy-Item -LiteralPath $old.FullName -Destination "$share\old.msi"
Copy-Item -LiteralPath $new[0].FullName -Destination "$share\www\roomlerd-smoke.msi"
@{ filename = 'roomlerd-smoke.msi'; uri = '/roomlerd-smoke.msi'; digest = 'sha256:' + (Get-FileHash -LiteralPath $new[0].FullName).Hash.ToLowerInvariant() } |
  ConvertTo-Json | Set-Content -LiteralPath "$share\www\api\agent\installer\peruser\health" -Encoding utf8NoBOM
$port = 18124
@'
import functools, http.server, sys
class H(http.server.SimpleHTTPRequestHandler):
    def guess_type(self, path):
        return 'application/octet-stream' if path.endswith('.msi') else 'application/json'
http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), functools.partial(H, directory=sys.argv[2])).serve_forever()
'@ | Set-Content -LiteralPath (Join-Path $env:RUNNER_TEMP 'smoke-3331.py') -Encoding ascii

. "$PSScriptRoot\account.ps1"
$policyWas = Enable-UserInstalls

# The versions Windows Installer has on record for one account, S-1-5-18 for the machine.
function Get-Version([string]$sid) {
  @(Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\$sid\Products" -ErrorAction SilentlyContinue |
    ForEach-Object { Get-ItemProperty (Join-Path $_.PSPath 'InstallProperties') -ErrorAction SilentlyContinue } |
    Where-Object { $_.DisplayName -like 'Roomler*' } | ForEach-Object { "$($_.DisplayVersion)" })
}
function Assert-Gone([string]$label, $who) {
  $left = @(Get-Version $who.Sid)
  if ($left) { Add-Wrong "${label}: the product is still installed for the account ($($left -join ', '))" }
  $tasks = @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { $_.TaskName -in 'Roomler', "Roomler-$($who.Sid)" })
  if ($tasks) { Add-Wrong "${label}: the task is still there ($($tasks.TaskName -join ', '))" }
  if (Test-Path "$env:SystemDrive\Users\$($who.Name)\AppData\Local\Programs\Roomler\roomlerd.exe") { Add-Wrong "${label}: roomlerd.exe is still in the account's folder" }
}

$uninstall = "& '$share\install.ps1' -Uninstall"
$feed = Start-Process python -ArgumentList "`"$(Join-Path $env:RUNNER_TEMP 'smoke-3331.py')`"", "$port", "`"$share\www`"" -PassThru -WindowStyle Hidden
try {
  $one = New-Person 'smoke-one'
  $two = New-Person 'smoke-two'
  foreach ($i in 1..40) {
    try { $null = Invoke-WebRequest "http://127.0.0.1:$port/api/agent/installer/peruser/health" -TimeoutSec 5; break }
    catch { if ($i -eq 40) { throw "the server of this step does not answer: $($_.Exception.Message)" }; Start-Sleep -Milliseconds 500 }
  }

  # 1. roomlerd's own look at what is installed: the version of a per-user product.
  $r = Invoke-As $one 'user-1-old' "`$p = Start-Process msiexec.exe -ArgumentList '/i `"$share\old.msi`" /qn /norestart' -Wait -PassThru; exit `$p.ExitCode"
  if ($r.Exit -ne 0 -or (Get-Version $one.Sid) -notcontains $oldVersion) { throw "user-1-old: msiexec exited $($r.Exit), so the cells after it prove nothing" }
  $hives = foreach ($h in 'HKLM:', "Registry::HKEY_USERS\$($one.Sid)") {
    Get-ChildItem "$h\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall" -ErrorAction SilentlyContinue | Where-Object { "$($_.GetValue('DisplayName'))" -like 'Roomler*' } | ForEach-Object { $_.Name }
  }
  Write-Host "user-1-old: the entry in Apps: $($hives -join '; ')"
  $r = Invoke-As $one 'user-1-look' "& '$share\roomlerd.exe' sweep-old-versions --dry-run --flavour peruser; exit `$LASTEXITCODE"
  if ($r.Text -notmatch "\[dry-run\] msiexec /x \{[0-9A-F-]{36}\} $([regex]::Escape($oldVersion))\b") { Add-Wrong "user-1-look: roomlerd does not name the installed per-user $oldVersion" }

  # 2. Its owner removes it, with no elevation, under the name it had before FR-133 P1.
  $r = Invoke-As $one 'user-2-uninstall-old' $uninstall
  if ($r.Text -match 'perMachine|ELEVATED') { Add-Wrong 'user-2-uninstall-old: the script takes the per-user product for a per-Machine one' }
  Assert-Gone 'user-2-uninstall-old' $one

  # 3. The script's own install names the product code of what it put in.
  $r = Invoke-As $one 'user-3-install' "& '$share\install.ps1' -Role daemon-user -Server http://127.0.0.1:$port -NoEnroll -SkipDesktop"
  if ($r.Exit -ne 0 -or -not (Get-Version $one.Sid)) { throw "user-3-install: the script exited $($r.Exit), so the cells after it prove nothing" }
  if ($r.Text -notmatch 'uninstall later with: msiexec /x \{[0-9A-F-]{36}\}') { Add-Wrong 'user-3-install: the script does not name the product it has just installed' }

  # 3b. A healthy install is named by the dry run, with its version (#3331).
  $has = @(Get-Version $one.Sid)[0]
  $r = Invoke-As $one 'user-3-look' "& '$share\roomlerd.exe' sweep-old-versions --dry-run --flavour peruser; exit `$LASTEXITCODE"
  if ($r.Text -notmatch "(?m)^per-user $([regex]::Escape($has)) \{[0-9A-F-]{36}\}: (kept|would be removed) ") { Add-Wrong "user-3-look: the dry run does not name the installed per-user $has" }

  # 4. Another account's look finds nothing of its own, and leaves this one alone.
  $r = Invoke-As $two 'user-4-another' $uninstall
  if ($r.Text -notmatch "no Roomler MSI registered for the account $($two.Name) or machine-wide") { Add-Wrong 'user-4-another: an account with no install is not told so, by its name' }
  if (-not (Get-Version $one.Sid)) { Add-Wrong "user-4-another: another account's -Uninstall removed the product" }

  # 5. And its owner removes it.
  $r = Invoke-As $one 'user-5-uninstall' $uninstall
  Assert-Gone 'user-5-uninstall' $one

  # 6. The per-Machine product still asks for an administrator.
  Invoke-Msi '/i' $machine[0].FullName (Join-Path $logDir 'user-6-permachine.log') ''
  $r = Invoke-As $one 'user-6-permachine' $uninstall
  if ($r.Text -notmatch 'is a perMachine install') { Add-Wrong 'user-6-permachine: a standard user is not told that this one needs an administrator' }
  if (-not (Get-Version 'S-1-5-18')) { Add-Wrong 'user-6-permachine: a standard user removed the per-Machine product' }
  Invoke-Msi '/x' $machine[0].FullName (Join-Path $logDir 'user-6-permachine-uninstall.log') ''
} finally {
  Stop-Process -Id $feed.Id -Force -ErrorAction SilentlyContinue
  Restore-UserInstalls $policyWas
}
if ($wrong) { throw "#3331: $($wrong -join ' | ')" }
Write-Host 'OK: a per-user install is its own account''s to see and to remove, with no elevation'
