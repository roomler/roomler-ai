# #5356 - an uninstall takes the desktop app with it, which no package brought: the program,
# also while it runs, its files, its entry for the sign-in and the daemon's firewall rule.
# An upgrade and a repair leave it, and nobody else's program or rule goes. Of the entries
# that name another install of ours, the per-Machine package takes the one whose install is gone.
#
# The per-Machine package first, then the per-user one, on this script's own account. The
# app here is a stand-in with its name. Runs on a throwaway Windows runner, as an
# administrator, with no Roomler product installed.
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5356, the desktop app after an uninstall::$what" }

$standIn = Join-Path $env:RUNNER_TEMP 'roomler-desktop.exe'
'static class P { static void Main() { System.Threading.Thread.Sleep(600000); } }' | Set-Content -LiteralPath "$standIn.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$standIn" "$standIn.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
$run = 'Software\Microsoft\Windows\CurrentVersion\Run'
function Get-Entry([string]$hive) { (Get-ItemProperty "${hive}:\$run" -ErrorAction SilentlyContinue).'Roomler Desktop' }
function Get-Rules { @(Get-NetFirewallRule -DisplayName 'Roomler UDP-In (roomlerd)' -ErrorAction SilentlyContinue | Get-NetFirewallApplicationFilter | ForEach-Object Program | Sort-Object) }
function Start-App([string]$exe) {
  $p = Start-Process -FilePath $exe -PassThru
  Start-Sleep -Milliseconds 500
  if ($p.HasExited) { throw "$exe does not run: this cell proves nothing" }
  $p
}

# Another install's app, and its rule: they stay through all of it.
$elsewhere = Join-Path $env:RUNNER_TEMP 'another-install'
New-Item -ItemType Directory -Path $elsewhere -Force | Out-Null
Copy-Item -LiteralPath $standIn -Destination "$elsewhere\roomler-desktop.exe" -Force
$theirs = Start-App "$elsewhere\roomler-desktop.exe"
$rule = @{ DisplayName = 'Roomler UDP-In (roomlerd)'; Direction = 'Inbound'; Action = 'Allow'; Protocol = 'UDP' }

function Test-Package([string]$label, [string]$msi, [string]$folder, [string]$hive) {
  $app = Join-Path $folder 'roomler-desktop.exe'
  $files = $app, "$app.version", "$app.old", "$app.old.2"
  Invoke-Msi '/i' $msi (Join-Path $logDir "$label-1-install.log") ''
  # The service fetches the released app where there is none, right after the install, enrolled
  # or not. It is stopped until the stand-in is in place, or it would put its own over it.
  $service = Get-Service -Name Roomler -ErrorAction SilentlyContinue
  if ($service) { Stop-Service -Name Roomler -Force; $service.WaitForStatus('Stopped', '00:00:30') }
  Get-Process roomler-desktop -ErrorAction SilentlyContinue | Where-Object Id -ne $theirs.Id | Stop-Process -Force
  foreach ($file in $app, "$app.old") { Copy-Item -LiteralPath $standIn -Destination $file -Force }
  # And it takes the app for an old one where the marker beside it names another version.
  $version = ("$(& "$folder\roomler.exe" --version)" -split ' ')[1]
  if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "${label}: roomler --version says '$version'" }
  Set-Content -LiteralPath "$app.version" -Value $version -NoNewline
  Set-Content -LiteralPath "$app.old.2" -Value 'smoke'
  if (-not (Test-Path "${hive}:\$run")) { New-Item "${hive}:\$run" -Force | Out-Null }
  Set-ItemProperty "${hive}:\$run" -Name 'Roomler Desktop' -Value "`"$app`" --autostart"
  $p = Start-App $app
  if ($service) {
    Start-Service -Name Roomler
    Start-Sleep -Seconds 10
    if ($p.HasExited -or -not (Test-Path -LiteralPath "$app.old.2")) { throw "${label}: the service replaced the stand-in: this cell proves nothing" }
  }

  Invoke-Msi '/f' $msi (Join-Path $logDir "$label-2-repair.log") ''
  if ($p.HasExited) { Add-Wrong "${label}: a repair ended the desktop app" }
  $gone = @($files | Where-Object { -not (Test-Path -LiteralPath $_) })
  if ($gone) { Add-Wrong "${label}: a repair took $($gone -join ', ')" }

  # Right before the uninstall: the service takes every rule of this name out as it starts,
  # and makes its own.
  Get-NetFirewallRule -DisplayName $rule.DisplayName -ErrorAction SilentlyContinue | Remove-NetFirewallRule
  foreach ($at in $folder, $elsewhere) { New-NetFirewallRule @rule -Program "$at\roomlerd.exe" | Out-Null }
  if (@(Get-Rules).Count -ne 2) { throw "${label}: the two firewall rules are not there: this cell proves nothing" }
  # The machine's package goes through the entries of everybody who is signed in, and this
  # account is. An entry that names the app in the package's own folder goes. So does one that
  # names it in another folder on a fixed disk, where neither the app nor a daemon beside it is
  # there any more: what a removed install has left. Where one of the two is there, the entry
  # stays, and two-people.ps1 has those cells.
  $localService = 'Registry::HKEY_USERS\S-1-5-19\' + $run
  $goneEntry = "`"$elsewhere\gone\roomler-desktop.exe`" --autostart"
  if ($hive -eq 'HKLM') {
    foreach ($key in $localService, "HKCU:\$run") { if (-not (Test-Path $key)) { New-Item $key -Force | Out-Null } }
    Set-ItemProperty $localService -Name 'Roomler Desktop' -Value "`"$app`" --autostart"
    Set-ItemProperty "HKCU:\$run" -Name 'Roomler Desktop' -Value $goneEntry
  }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  Invoke-Msi '/x' $msi (Join-Path $logDir "$label-3-uninstall.log") ''
  Write-Host "${label}: the uninstall took $([int]$clock.Elapsed.TotalSeconds) s"
  Select-String -LiteralPath (Join-Path $logDir "$label-3-uninstall.log") -SimpleMatch 'roomler_msi_ca: sweep:' | ForEach-Object { Write-Host "${label}: $($_.Line.Trim())" }
  if (-not $p.HasExited) { Add-Wrong "${label}: the desktop app runs on"; $p.Kill() }
  $left = @($files | Where-Object { Test-Path -LiteralPath $_ })
  if ($left) { Add-Wrong "${label}: still there: $($left -join ', ')" }
  if (Test-Path -LiteralPath $folder) { Add-Wrong "${label}: the folder is still there, with '$(@(Get-ChildItem -LiteralPath $folder -Force).Name -join ', ')'" }
  if (Get-Entry $hive) { Add-Wrong "${label}: the entry for the sign-in is still there: $(Get-Entry $hive)" }
  if ($hive -eq 'HKLM') {
    $theirEntry = (Get-ItemProperty $localService -ErrorAction SilentlyContinue).'Roomler Desktop'
    if ($theirEntry) { Add-Wrong "${label}: another account's entry for the sign-in is still there: $theirEntry" }
    if (Get-Entry 'HKCU') { Add-Wrong "${label}: this account's entry names the app of a removed install: want it gone, found '$(Get-Entry 'HKCU')'" }
    Remove-ItemProperty "HKCU:\$run" -Name 'Roomler Desktop' -ErrorAction SilentlyContinue
  }
  $rules = Get-Rules
  if ("$rules" -ne "$elsewhere\roomlerd.exe") { Add-Wrong "${label}: the firewall rules name '$($rules -join ', ')', want the other install's alone" }
  if ($theirs.HasExited) { Add-Wrong "${label}: another install's desktop app was ended" }
  Get-NetFirewallRule -DisplayName $rule.DisplayName -ErrorAction SilentlyContinue | Where-Object { ($_ | Get-NetFirewallApplicationFilter).Program -like "$folder\*" } | Remove-NetFirewallRule
  Remove-Item -LiteralPath $files -Force -ErrorAction SilentlyContinue
}

try {
  Test-Package 'app-machine' (Join-Path $env:RUNNER_TEMP 'pm-msi\pm-7.msi') "$env:ProgramFiles\Roomler" 'HKLM'
  $msi = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'held') -Recurse -Filter 'branch-*-peruser.msi')
  if ($msi.Count -ne 1) { throw "want one per-user MSI, found $($msi.Count)" }
  Test-Package 'app-user' $msi[0].FullName "$env:LOCALAPPDATA\Programs\Roomler" 'HKCU'
} finally {
  if (-not $theirs.HasExited) { $theirs.Kill() }
  Get-NetFirewallRule -DisplayName $rule.DisplayName -ErrorAction SilentlyContinue | Remove-NetFirewallRule
}
if ($wrong) { Write-Host "$($wrong.Count) wrong"; exit 1 }
Write-Host 'OK: an uninstall takes the desktop app, its entry and the firewall rule of its own folder, the per-Machine one also the entry of a removed install, and nothing of an install that is there'
