# #5356 - the package for the whole computer, and two people who are signed in at once, each
# an account that is no administrator, in a session of its own. One is at the screen, and the
# other has switched away, as on a computer that two people share.
#   The desktop app that runs from the package's folder ends in both sessions, and with it go
#   its files and both entries that start it at the sign-in.
#   An entry of ours goes too where the install that it names was removed: the app is not
#   there, and no daemon beside it. One whose program is there is never touched, and neither
#   is one that names somebody else's program.
# Runs on a throwaway Windows runner, as an administrator, with no Roomler product installed.
# $Build: the per-Machine MSI under test.
param([string]$Build, [int]$Rounds = 1)
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if (-not $Build) { $Build = Join-Path $env:RUNNER_TEMP 'pm-msi\pm-7.msi' }
$logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'
$share = "$env:SystemDrive\smoke-5356"
New-Item -ItemType Directory -Path $share, $logDir -Force | Out-Null
icacls $share /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
. "$PSScriptRoot\account.ps1"
. "$PSScriptRoot\signed-in.ps1"
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5356, two people who are signed in::$what" }

$folder = "$env:ProgramFiles\Roomler"
$app = "$folder\roomler-desktop.exe"
$standIn = Join-Path $env:RUNNER_TEMP 'two-people\roomler-desktop.exe'
New-Item -ItemType Directory -Path (Split-Path $standIn) -Force | Out-Null
'static class P { static void Main() { System.Threading.Thread.Sleep(900000); } }' | Set-Content -LiteralPath "$standIn.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$standIn" "$standIn.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }

function Get-RunKey($who) { "Registry::HKEY_USERS\$($who.Sid)\Software\Microsoft\Windows\CurrentVersion\Run" }
function Set-Entry($who, [string]$program) {
  $key = Get-RunKey $who
  if (-not (Test-Path $key)) { New-Item $key -Force | Out-Null }
  Set-ItemProperty $key -Name 'Roomler Desktop' -Value "`"$program`" --autostart"
}
function Get-Entry($who) { (Get-ItemProperty (Get-RunKey $who) -ErrorAction SilentlyContinue).'Roomler Desktop' }
function Test-Entry([string]$label, $who, [string]$program, [bool]$stays, [string]$why) {
  $is = Get-Entry $who
  $want = if ($stays) { "`"$program`" --autostart" }
  if ($is -ne $want) { Add-Wrong "${label}: the entry of $($who.Name) is '$is', want '$want': $why" }
}
function Get-Apps { @(Get-CimInstance Win32_Process -Filter "Name='roomler-desktop.exe'" -OperationTimeoutSec 60 | Where-Object ExecutablePath -eq $app) }
function Uninstall([string]$label) {
  $log = Join-Path $logDir "$label.log"
  Invoke-Msi '/x' $Build $log ''
  Select-String -LiteralPath $log -SimpleMatch 'roomler_msi_ca: sweep:' | ForEach-Object { Write-Host "${label}: $($_.Line -replace '^.*?roomler_msi_ca: ', '')" }
}
# The package with a stand-in for the app, which the service would fetch, as in desktop-app.ps1.
function Install([string]$label) {
  Invoke-Msi '/i' $Build (Join-Path $logDir "$label.log") ''
  Stop-Service -Name Roomler -Force
  (Get-Service -Name Roomler).WaitForStatus('Stopped', '00:00:30')
  Get-Process roomler-desktop -ErrorAction SilentlyContinue | Stop-Process -Force
  Copy-Item -LiteralPath $standIn -Destination $app -Force
  $version = ("$(& "$folder\roomler.exe" --version)" -split ' ')[1]
  if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "${label}: roomler --version says '$version'" }
  Set-Content -LiteralPath "$app.version" -Value $version -NoNewline
}

$a = $b = $null
try {
  Enable-SignIn
  $a = New-SignedIn 'smoke-5356-a'
  Disconnect-Session $a
  $b = New-SignedIn 'smoke-5356-b'
  foreach ($round in 1..$Rounds) {
    # 1. Both run the app of the package.
    $label = "people-$round-1-both"
    Install "$label-in"
    foreach ($who in $a, $b) {
      Set-Entry $who $app
      $null = Start-There $who "Start-Process -FilePath '$app'"
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (@(Get-Apps).Count -lt 2 -and $clock.Elapsed.TotalSeconds -lt 30) { Start-Sleep -Milliseconds 500 }
    $sessions = @(Get-Apps | ForEach-Object SessionId | Sort-Object -Unique)
    if ($sessions.Count -ne 2) { throw "${label}: the app runs in the sessions '$sessions', want two: this cell proves nothing" }
    Uninstall "$label-out"
    if (Get-Apps) { Add-Wrong "${label}: the app runs on in the sessions $(@(Get-Apps | ForEach-Object SessionId) -join ', ')"; Get-Apps | ForEach-Object { Stop-Process -Id $_.ProcessId -Force } }
    if (Test-Path -LiteralPath $folder) { Add-Wrong "${label}: the folder is still there, with '$(@(Get-ChildItem -LiteralPath $folder -Force).Name -join ', ')'" }
    foreach ($who in $a, $b) { Test-Entry $label $who $app $false "the package's own app is gone" }

    # 2. What a removed per-user install has left, and an install of the other one's that is there.
    $label = "people-$round-2-removed"
    $gone = "$($a.Home)\AppData\Local\Programs\Roomler\roomler-desktop.exe"
    $there = "$($b.Home)\elsewhere\roomler-desktop.exe"
    New-Item -ItemType Directory -Path (Split-Path $there) -Force | Out-Null
    Copy-Item -LiteralPath $standIn -Destination $there -Force
    Install "$label-in"
    Set-Entry $a $gone; Set-Entry $b $there
    Uninstall "$label-out"
    Test-Entry $label $a $gone $false 'it names the app of a removed install'
    Test-Entry $label $b $there $true 'its program is there'

    # 3. An app that is only away for a moment, beside its daemon, and somebody else's program.
    $label = "people-$round-3-others"
    Move-Item -LiteralPath $there -Destination (Join-Path (Split-Path $there) 'roomlerd.exe') -Force
    $other = "$($a.Home)\gone\other.exe"
    Install "$label-in"
    Set-Entry $a $other; Set-Entry $b $there
    Uninstall "$label-out"
    Test-Entry $label $a $other $true 'its program is not ours'
    Test-Entry $label $b $there $true 'its install is there'
    foreach ($who in $a, $b) { Remove-ItemProperty (Get-RunKey $who) -Name 'Roomler Desktop' -ErrorAction SilentlyContinue }
  }
} finally {
  foreach ($who in $a, $b) { if ($who) { Close-Session $who } }
}
if ($wrong) { Write-Host "$($wrong.Count) wrong"; exit 1 }
Write-Host "OK: $Rounds rounds; an uninstall ends the app of everybody who is signed in, and leaves no entry of a removed install"
