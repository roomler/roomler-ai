# #5330 - what a per-user package up to 0.4.261 left in a folder chosen by hand.
# Windows Installer has no record of that folder (no component of the package has a file
# for its key path), so the old product's removal deletes in the default folder. The old
# programs stayed, and their folder stayed first in the account's PATH: `roomler` in a
# new window started the old version.
#
# Published packages in another folder, then this build over them. Runs on a throwaway
# Windows runner, as an administrator, with no Roomler product installed, on the per-user
# MSI of the main job's FR-133 step, and leaves none.
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# As in the main job (#3810): Restart Manager, which the per-user package has on, shuts
# down whoever has one of our files open, and that can be the runner's own daemon. This
# job was lost once, some 40 installations long, in the way testing.md describes.
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Installer'
if (-not (Test-Path $policy)) { New-Item -Path $policy -Force | Out-Null }
New-ItemProperty -Path $policy -Name 'DisableAutomaticApplicationShutdown' -PropertyType DWord -Value 1 -Force | Out-Null
$own = "$env:LOCALAPPDATA\Programs\Roomler"
$base = "$env:SystemDrive\smoke-5330"
$share = "$base\share"
$package = 'LICENSE.txt', 'README.txt', 'msvcp140.dll', 'roomler.exe', 'roomlerd.exe', 'roomlerdw.exe', 'vcruntime140.dll', 'vcruntime140_1.dll', 'wintun.dll'
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5330, a folder chosen by hand::$what" }
. "$PSScriptRoot\account.ps1"

# Pinned: the last two releases whose package takes a folder, and the one after them, which
# takes none and does not have this step either.
function Save-Published([string]$version, [string]$sha256) {
  $path = Join-Path $share "$version.msi"
  $url = "https://github.com/$env:GITHUB_REPOSITORY/releases/download/agent-v$version/roomlerd-$version-x86_64-pc-windows-msvc.msi"
  Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -MaximumRetryCount 3 -RetryIntervalSec 5 -Uri $url -OutFile $path
  $got = (Get-FileHash -LiteralPath $path).Hash.ToLowerInvariant()
  if ($got -ne $sha256) { throw "agent-v${version}: sha256 $got, want $sha256" }
  $path
}

# This branch's per-user MSI as a later release, with $more changed in it. Its programs
# are the same files, which state this build's own version.
function New-Build([string]$version, [string]$name, [string[]]$more) {
  $path = Join-Path $share $name
  Copy-Item -LiteralPath $script:branch -Destination $path -Force
  $code = '1F2D7B1C-8B2F-4D2E-B1A3-6B1E2C7E4D91'
  $programs = foreach ($row in "``FileName``='roomlerd.exe'", "``File``='roomlerdw_exe'", "``FileName``='roomler.exe'") {
    if (-not (Get-MsiValue $path "SELECT ``FileName`` FROM ``File`` WHERE $row")) { throw "no $row in the File table" }
    "UPDATE ``File`` SET ``Version``='$version.0' WHERE $row"
  }
  Edit-Msi $path (@(
      "UPDATE ``Property`` SET ``Value``='$version' WHERE ``Property``='ProductVersion'",
      "UPDATE ``Property`` SET ``Value``='{$([guid]::NewGuid().ToString().ToUpperInvariant())}' WHERE ``Property``='ProductCode'",
      "DELETE FROM ``Upgrade``",
      "INSERT INTO ``Upgrade`` (``UpgradeCode``, ``VersionMax``, ``Attributes``, ``ActionProperty``) VALUES ('{$code}', '$version', 5, 'WIX_UPGRADE_DETECTED')",
      "INSERT INTO ``Upgrade`` (``UpgradeCode``, ``VersionMin``, ``Attributes``, ``ActionProperty``) VALUES ('{$code}', '$version', 2, 'WIX_DOWNGRADE_DETECTED')"
    ) + $programs + $more)
  $wi = New-Object -ComObject WindowsInstaller.Installer
  $info = $wi.GetType().InvokeMember('SummaryInformation', 'GetProperty', $null, $wi, @([string]$path, 1))
  [void]$info.GetType().InvokeMember('Property', 'SetProperty', $null, $info, @(9, "{$([guid]::NewGuid().ToString().ToUpperInvariant())}"))
  [void]$info.GetType().InvokeMember('Persist', 'InvokeMethod', $null, $info, $null)
  foreach ($o in $info, $wi) { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($o) }
  [GC]::Collect(); [GC]::WaitForPendingFinalizers()
  $path
}

# --- what an account has: this script's own, or $who's ---
function Get-UserPath($who) {
  $sid = if ($who) { $who.Sid } else { [Security.Principal.WindowsIdentity]::GetCurrent().User.Value }
  $key = [Microsoft.Win32.Registry]::Users.OpenSubKey("$sid\Environment")
  if (-not $key) { throw 'an account''s PATH cannot be read: its hive is not loaded' }
  try { "$($key.GetValue('Path', '', 'DoNotExpandEnvironmentNames'))" } finally { $key.Close() }
}
# This account's PATH in the registry's own form: [Environment] would write it as plain
# text, in which Windows fills no variable in.
function Set-UserPath([string[]]$entries) {
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
  try { $key.SetValue('Path', ($entries -join ';'), 'ExpandString') } finally { $key.Close() }
}
# What an update may not change of it: the value's type, and every entry that is not of a
# folder called Roomler, as it is written and in its order.
function Get-RestOfPath {
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
  try { $kind = $key.GetValueKind('Path') } finally { $key.Close() }
  "${kind}: $(@((Get-UserPath) -split ';' | Where-Object { $_ -and $_ -notlike '*Roomler*' }) -join ';')"
}
function Get-OurEntries { @((Get-UserPath) -split ';' | Where-Object { $_ -like '*Roomler*' }) }
function Get-Files([string]$folder) {
  @(Get-ChildItem -LiteralPath $folder -Recurse -Force -File -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName.Substring($folder.Length + 1) } | Sort-Object)
}
function Get-Sums([string]$folder) {
  (Get-Files $folder | ForEach-Object { "$_ $((Get-FileHash -LiteralPath (Join-Path $folder $_)).Hash)" }) -join "`n"
}
function Get-PackageSums([string]$folder) {
  ($package | ForEach-Object { "$_ $((Get-FileHash -LiteralPath (Join-Path $folder $_) -ErrorAction SilentlyContinue).Hash)" }) -join "`n"
}
# What is in the folder and not of the package: the person's own, and the desktop app that
# the daemon fetches beside itself.
function Get-Others([string]$folder) { @(Get-Files $folder | Where-Object { $package -notcontains $_ }) }
function Get-OthersSums([string]$folder) { (Get-Others $folder | ForEach-Object { "$_ $((Get-FileHash -LiteralPath (Join-Path $folder $_)).Hash)" }) -join "`n" }
# $what with the PATH of a window opened now.
function Use-NewWindow([scriptblock]$what) {
  $was = $env:PATH
  try {
    $env:PATH = [Environment]::ExpandEnvironmentVariables("$([Environment]::GetEnvironmentVariable('PATH', 'Machine'));$(Get-UserPath)")
    & $what
  } finally { $env:PATH = $was }
}
# What `roomler` is there, and what it says of its version.
function Get-InNewWindow {
  Use-NewWindow {
    $first = @(cmd /d /c where roomler 2>$null)[0]
    if ($first) { "$first $(& $first --version 2>$null | Select-Object -First 1)" } else { 'nothing' }
  }
}

function Test-New([string]$label) {
  $missing = @($package | Where-Object { -not (Test-Path -LiteralPath (Join-Path $own $_)) })
  if ($missing) { Add-Wrong "${label}: the new package lacks $($missing -join ', ')" }
  $window = Get-InNewWindow
  Write-Host "${label}: in a new window: $window"
  if ($window -ne "$own\roomler.exe $says") { Add-Wrong "${label}: a new window starts '$window', want $own\roomler.exe $says" }
}
# The end of an update: the new package in its own folder, one entry of ours, and in the
# other folder only $stays.
function Test-Clean([string]$label, [string]$other, [string[]]$stays) {
  $entries = @(Get-OurEntries) -join ';'; $left = @(Get-Files $other); $there = Test-Path -LiteralPath $other
  Write-Host "${label}: PATH, ours: $entries; ${other}: $(if ($left) { $left -join ', ' } elseif ($there) { 'empty' } else { 'gone' })"
  if ($entries -ne "$own\") { Add-Wrong "${label}: PATH has '$entries', want one entry of ours, $own\" }
  if (($left -join '|') -ne (@($stays | Sort-Object) -join '|')) { Add-Wrong "${label}: $other holds '$($left -join ', ')', want '$($stays -join ', ')'" }
  if (-not $stays -and $there) { Add-Wrong "${label}: the folder $other is still there" }
  Test-New $label
}
# The old package in $folder, whole, and that folder in PATH: what each cell starts from.
function Install-Old([string]$label, [string]$msi, [string]$folder) {
  Invoke-Msi '/i' $msi (Join-Path $logDir "$label.log") "APPLICATIONFOLDER=$folder"
  $files = Get-Files $folder
  if (@($package | Where-Object { $files -notcontains $_ }) -or (Get-OurEntries) -notcontains "$folder\") {
    throw "${label}: the published package is not in the folder it was given, so this cell proves nothing: $($files -join ', '); PATH $(Get-OurEntries)"
  }
}
$lineOf = 'clean-old-folder: '
# What the step wrote since the last time this was asked.
$script:lines = 0
function Write-StepLine([string]$label) {
  $logs = @(Get-ChildItem (Join-Path $env:LOCALAPPDATA 'roomler\roomler\data\logs') -Filter 'roomlerd.log*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime)
  $said = @($logs | ForEach-Object { Select-String -LiteralPath $_.FullName -SimpleMatch $lineOf } | ForEach-Object { $_.Line })
  $new = @($said | Select-Object -Skip $script:lines)
  $script:lines = $said.Count
  $script:said = $new -join ' | '
  Write-Host "${label}: the step says: $(if ($new) { $script:said } else { 'nothing' })"
  # How long it took, by its own end line.
  $script:stepMs = if ("$new" -match 'elapsed_ms=(\d+)') { [int]$Matches[1] } else { $null }
}
function Update([string]$label, [string]$msi) {
  $rest = Get-RestOfPath
  Invoke-Msi '/i' $msi (Join-Path $logDir "$label.log") ''
  Write-StepLine $label
  $now = Get-RestOfPath
  if ($now -cne $rest) { Add-Wrong "${label}: the rest of PATH was '$rest', and is '$now'" }
}
# The end of a cell. What it left is said, and then taken away: the next one starts clean.
function Uninstall([string]$label, [string]$msi) {
  Invoke-Msi '/x' $msi (Join-Path $logDir "$label.log") ''
  if (@(Get-OurEntries)) { Add-Wrong "${label}: PATH still has $(Get-OurEntries)" }
  Clear-Cell
}
function Clear-Cell {
  Remove-Item -LiteralPath $f -Recurse -Force -ErrorAction SilentlyContinue
  Set-UserPath @((Get-UserPath) -split ';' | Where-Object { $_ -notlike '*Roomler*' })
}
function Get-Daemon([string]$folder) {
  @(Get-CimInstance Win32_Process -Filter "Name='roomlerd.exe' OR Name='roomlerdw.exe'" -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$folder\*" })
}
# The daemon alone, without its launcher and without a step of the installer.
function Get-Runs([string]$folder) { @(Get-Daemon $folder | Where-Object { $_.Name -eq 'roomlerd.exe' -and $_.CommandLine -match ' run( |$)' }) }
function Stop-All {
  Get-Process -Name 'roomler-desktop' -ErrorAction SilentlyContinue | ForEach-Object { $_.Kill($true); $null = $_.WaitForExit(10000) }
  @(Get-Daemon '*') | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}
# The config of an enrolled device, in the account that runs this. Nothing answers on this
# port, so the daemon retries and stays up.
$writeConfig = @'
$c = Join-Path $env:APPDATA 'roomler\roomler\config'; New-Item -ItemType Directory -Force -Path $c | Out-Null; $none = '0' * 24
@('server_url = "http://127.0.0.1:9"', 'agent_token = "smoke"', "agent_id = `"$none`"", "tenant_id = `"$none`"", 'machine_id = "smoke"', 'machine_name = "smoke"') |
  Set-Content -Encoding ascii -Path (Join-Path $c 'config.toml')
'@

# --- the packages ---
New-Item -ItemType Directory -Path $share -Force | Out-Null
$branch = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'fr133\branch-*-peruser.msi'))
if ($branch.Count -ne 1) { throw 'want the per-user MSI of the FR-133 step' }
$branch = $branch[0].FullName
if (Test-Path -LiteralPath $own) { throw "$own is there before the first run" }
if (@(Get-OurEntries)) { throw "PATH names Roomler before the first run: $(Get-OurEntries)" }
# An entry with a variable in it, whatever the runner's PATH has.
Set-UserPath (@('%USERPROFILE%\smoke-5330') + ((Get-UserPath) -split ';'))
$p260 = Save-Published '0.4.260' '14803259e9de7b6ee19c5a74510e341b38f1f5b8cb8ff5e1aaa32acc0232b1f7'
$p261 = Save-Published '0.4.261' 'fa3466107632027da1b4b9c7c280b446a06a96e7292322876ae92f56b39fd19f'
$p262 = Save-Published '0.4.262' '8ca0683a657baac21f8b47c99c4bb57239bac009e82580430ecff13ef01113f3'
$new = New-Build '0.4.9401' 'new.msi' @()
$next = New-Build '0.4.9402' 'next.msi' @()
$kept = 3..6 | ForEach-Object { New-Build "0.4.940$_" "kept-$_.msi" @() }
$later = New-Build '0.4.9407' 'later.msi' @()
# The task's registration, the last step ahead of the commit, asks for a verb there is
# not, and its failure counts (64 is "continue").
$type = [int](Get-MsiValue $branch "SELECT ``Type`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")
$failing = "UPDATE ``CustomAction`` SET ``Type``=$($type -band -bnot 64), ``Target``='no-such-verb' WHERE ``Action``='RegisterAutostart'"
$fails = New-Build '0.4.9401' 'fails.msi' @($failing)
# The same failure one step later, with this step before the commit: an ordinary
# deferred action (512 is "commit"), right after the task's registration. Ahead of it the
# step leaves the folder alone, because the task still starts the launcher in there.
$last = [int](Get-MsiValue $branch "SELECT ``Sequence`` FROM ``InstallExecuteSequence`` WHERE ``Action``='RegisterAutostart'")
$fail = $type -band -bnot 64
$type = [int]"0$(Get-MsiValue $branch "SELECT ``Type`` FROM ``CustomAction`` WHERE ``Action``='CleanOldFolder'")"
$tooEarly = New-Build '0.4.9401' 'too-early.msi' @(
  "UPDATE ``CustomAction`` SET ``Type``=$($type -band -bnot 512) WHERE ``Action``='CleanOldFolder'",
  "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=$($last - 2) WHERE ``Action``='RegisterAutostart'",
  "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=$($last - 1) WHERE ``Action``='CleanOldFolder'",
  "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('FailHere', $fail, 'roomlerdw_exe', 'no-such-verb')",
  "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('FailHere', 'NOT (REMOVE=`"ALL`")', $last)"
)
# The step ahead of the task's registration.
$aheadOfTheTask = New-Build '0.4.9401' 'ahead-of-the-task.msi' @(
  "UPDATE ``CustomAction`` SET ``Type``=$($type -band -bnot 512) WHERE ``Action``='CleanOldFolder'",
  "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=$($last - 1) WHERE ``Action``='CleanOldFolder'"
)
# This build without the step.
$without = New-Build '0.4.9401' 'without.msi' @("DELETE FROM ``InstallExecuteSequence`` WHERE ``Action``='CleanOldFolder'")

# 1. The control: without the step the old folder stays, whole and first in PATH.
$f = "$base\1\Roomler"
Install-Old 'old-1-published' $p261 $f
Update 'old-1-without-the-step' $without
$entries = (Get-OurEntries) -join ';'
if ((Get-Files $f).Count -ne $package.Count -or $entries -ne "$f\;$own\") { throw "CONTROL FAILED: without the step $f holds $(Get-Files $f), and PATH has $entries" }
$window = Get-InNewWindow
if ($window -notlike "$f\roomler.exe *0.4.261*") { throw "CONTROL FAILED: without the step a new window starts '$window'" }
Write-Host "old-1: without the step a new window starts '$window'"
$says = & "$own\roomler.exe" --version | Select-Object -First 1
if ($says -notlike 'roomler *') { throw "this build's roomler --version says '$says'" }
Write-Host "old-1: this build says '$says'"

# 2. The next update puts such a remainder right, and one that two published releases left:
#    0.4.260 in the folder and 0.4.262 over it, the control, and then the update from 0.4.262.
Update 'old-2-a-remainder' $next
Test-Clean 'old-2-a-remainder' $f @()
# Kept for the cells below: this build's programs, which nobody has signed.
$copies = "$base\copies"
New-Item -ItemType Directory -Path $copies | Out-Null
Copy-Item -LiteralPath $own -Destination "$copies\unsigned" -Recurse
Uninstall 'old-2-uninstall' $next
$f = "$base\2\Roomler"
Install-Old 'old-2-published' $p260 $f
Update 'old-2-published-update' $p262
$window = Get-InNewWindow
$left = Get-Files $f
Write-Host "old-2: over the published 0.4.262, $f holds $($left.Count) files, PATH, ours: $((Get-OurEntries) -join ';'), and a new window starts '$window'"
if ($left.Count -ne $package.Count) { throw "CONTROL FAILED: the published update left $($left -join ', ')" }
if ($window -notlike "$f\roomler.exe *0.4.260*") { throw "CONTROL FAILED: the published update leaves a new window with '$window'" }
# Beside it, four folders in PATH, in the form the package writes, with a roomlerd.exe that
# does not prove them: this build's own; the old one with a byte changed, so that its
# signature is broken; a program of another publisher's by that name; and ours of 0.4.262,
# whose package takes no folder, so somebody copied it. No roomler.exe is in them, which a
# new window would find.
Copy-Item -LiteralPath $f -Destination "$copies\changed" -Recurse
$file = [IO.File]::Open("$copies\changed\roomlerd.exe", 'Open', 'ReadWrite')
try { $file.Position = 0x4E; $byte = $file.ReadByte(); $file.Position = 0x4E; $file.WriteByte($byte -bxor 0x20) } finally { $file.Close() }
Copy-Item -LiteralPath $f -Destination "$copies\theirs" -Recurse
Copy-Item -LiteralPath (Get-Process -Id $PID).Path -Destination "$copies\theirs\roomlerd.exe" -Force
Copy-Item -LiteralPath $own -Destination "$copies\later" -Recurse
$whyNot = [ordered]@{
  unsigned = 'its programs do not carry our signature'
  changed  = 'its programs do not carry our signature'
  theirs   = 'its programs do not carry our signature'
  later    = 'its roomlerd.exe is of a release whose package takes no folder'
}
$are = foreach ($name in $whyNot.Keys) {
  Remove-Item -LiteralPath "$copies\$name\roomler.exe"
  $program = "$copies\$name\roomlerd.exe"; $signed = Get-AuthenticodeSignature -LiteralPath $program
  "${name}: $($signed.Status)$(if ($signed.Status -eq 'Valid') { if ($signed.SignerCertificate.Subject -like '*CN=G ROX LTD*') { ', ours' } else { ', another''s' } }), $((Get-Item -LiteralPath $program).VersionInfo.ProductVersion)"
}
Write-Host "old-2: the roomlerd.exe of four more folders in PATH: $($are -join ' | ')"
if ($are[0] -notlike 'unsigned: NotSigned, *' -or $are[1] -notlike 'changed: HashMismatch, 0.4.260*' -or
  $are[2] -notlike "theirs: Valid, another's, *" -or $are[3] -notlike 'later: Valid, ours, 0.4.262*') { throw "old-2: these programs are not what the cell wants them to be: $($are -join ' | ')" }
$sums = @{}; foreach ($name in $whyNot.Keys) { $sums[$name] = Get-Sums "$copies\$name" }
$path = (Get-UserPath) -split ';'
Set-UserPath (@($whyNot.Keys | ForEach-Object { "$copies\$_\" }) + $path)
Update 'old-2-published-remainder' $new
Test-Clean 'old-2-published-remainder' $f @()
foreach ($name in $whyNot.Keys) {
  $folder = "$copies\$name"
  if ((Get-Sums $folder) -ne $sums[$name]) { Add-Wrong "old-2: $folder is not whole: $(Get-Files $folder)" }
  if ((Get-UserPath) -split ';' -notcontains "$folder\") { Add-Wrong "old-2: PATH has lost $folder\" }
  if ($script:said -notlike "*$folder\ is left as it is: $($whyNot[$name])*") { Add-Wrong "old-2: the log does not say of $folder that $($whyNot[$name])" }
}
Write-Host "old-2: the four folders hold $(($whyNot.Keys | ForEach-Object { (Get-Files "$copies\$_").Count }) -join ', ') files"
Set-UserPath ((Get-UserPath) -split ';' | Where-Object { $_ -notlike "$copies\*" })
Remove-Item -LiteralPath $copies -Recurse -Force -ErrorAction SilentlyContinue
Uninstall 'old-2-published-uninstall' $new

# Where the task still starts Roomler from the old folder, the folder is left alone. The
# task is registered again by every update, so here the step comes right before that.
$f = "$base\2-task\Roomler"
Install-Old 'old-2-task' $p261 $f
$before = Get-Sums $f
Update 'old-2-task-update' $aheadOfTheTask
$entries = (Get-OurEntries) -join ';'
Write-Host "old-2-task-update: PATH, ours: $entries; $f holds $((Get-Files $f).Count) files"
if ((Get-Sums $f) -ne $before) { Add-Wrong "old-2-task-update: the task starts Roomler from $f, and it is not whole: $(Get-Files $f)" }
if ($entries -ne "$f\;$own\") { Add-Wrong "old-2-task-update: PATH has '$entries', want '$f\;$own\'" }
if ($script:said -notlike "*$f\ is left as it is: the account's task still starts Roomler from it*") { Add-Wrong 'old-2-task-update: the log does not say that the task still starts Roomler from the folder' }
# The update after it, with a program of the person's own in the folder by now. That stays,
# with the libraries it may need, and a new window still finds it.
Set-Content -LiteralPath "$f\tool.cmd" -Value '@echo mine' -Encoding ascii
Update 'old-2-tool' $next
$entries = (Get-OurEntries) -join ';'; $left = (Get-Files $f) -join ', '
$tool = "$(Use-NewWindow { cmd /d /c tool 2>$null })".Trim()
Write-Host "old-2-tool: PATH, ours: $entries; $f holds $left; its tool in a new window says '$tool'"
if ($left -ne ((@('tool.cmd') + ($package -like '*.dll') | Sort-Object) -join ', ')) { Add-Wrong "old-2-tool: $f holds '$left', want the person's program and the four libraries" }
if ($entries -ne "$own\;$f\") { Add-Wrong "old-2-tool: PATH has '$entries', want the new folder and then $f\" }
if ($tool -ne 'mine') { Add-Wrong "old-2-tool: the person's program in $f says '$tool' in a new window, want 'mine'" }
Test-New 'old-2-tool'
Set-UserPath ((Get-UserPath) -split ';' | Where-Object { $_ -ne "$f\" })
Uninstall 'old-2-tool-uninstall' $next

# 3. A failed update leaves the old version whole: every byte, PATH, and what a new window
#    starts. The control: with the step before the commit, the same failure costs the old
#    version its files. Then the update that does not fail, with files of the person's own
#    in the folder and the old daemon running out of it.
function Update-Failing([string]$label, [string]$msi) {
  $failed = $null
  try { Invoke-Msi '/i' $msi (Join-Path $logDir "$label.log") '' -NoAnnotation } catch { $failed = $_.Exception.Message }
  if ($failed -notlike '*exited 1603*') { throw "CONTROL FAILED: the update that has to fail ended with '$failed'" }
  Write-StepLine $label
}
$f = "$base\3\Roomler"
Install-Old 'old-3-control' $p261 $f
Update-Failing 'old-3-too-early' $tooEarly
if (@(Get-Files $f)) { throw "CONTROL FAILED: the step ran before the commit, and the old version still has $(Get-Files $f)" }
Write-Host 'old-3: with the step before the commit, a failed update leaves no file of the old version'
Invoke-Msi '/x' $p261 (Join-Path $logDir 'old-3-control-uninstall.log') ''
Clear-Cell

Install-Old 'old-3-published' $p261 $f
$before = Get-Sums $f; $path = Get-UserPath
Update-Failing 'old-3-fails' $fails
if ((Get-Sums $f) -ne $before) { Add-Wrong "old-3-fails: the old version is not whole: $(Get-Files $f)" }
if ((Get-UserPath) -ne $path) { Add-Wrong "old-3-fails: PATH was changed: $(Get-OurEntries)" }
$window = Get-InNewWindow
Write-Host "old-3-fails: in a new window: $window"
if ($window -notlike "$f\roomler.exe *0.4.261*") { Add-Wrong "old-3-fails: a new window starts '$window'" }

$mine = [ordered]@{ 'notes.txt' = 'mine'; 'sub\roomler.exe' = 'mine too' }
New-Item -ItemType Directory -Path "$f\sub" | Out-Null
foreach ($name in $mine.Keys) { Set-Content -LiteralPath (Join-Path $f $name) -Value $mine[$name] -NoNewline }
# The old launcher and its daemon, up and out of $f. It looks for no release.
$config = Join-Path $env:APPDATA 'roomler\roomler\config'
$env:ROOMLERD_AUTO_UPDATE = '0'
function Start-OldDaemon([string]$label) {
  & ([scriptblock]::Create($writeConfig))
  Start-Process -FilePath "$f\roomlerdw.exe" -ArgumentList 'run', '--supervisor', 'task'
  Start-Sleep -Seconds 45
  $up = @(Get-Daemon $f)
  if ($up.Count -lt 2) { throw "${label}: want the old launcher and its daemon running out of $f, found $($up.Count)" }
  $up
}
$null = Start-OldDaemon 'old-3'
# What the account starts Roomler by, each with the program it names: the app at sign-in,
# the shortcut in the Start menu, the task, and whatever else of its registry names the
# folder $other. Windows' own notes of what ran, and of the icons beside the clock, are
# left out: they start nothing.
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
function Get-SignInEntry { (Get-ItemProperty -LiteralPath $runKey -Name 'Roomler Desktop' -ErrorAction SilentlyContinue).'Roomler Desktop' }
function Get-Starts([string]$other) {
  "sign-in: $(Get-SignInEntry)"
  $shell = New-Object -ComObject WScript.Shell
  $menu = [Environment]::GetFolderPath('Programs')
  Get-ChildItem -LiteralPath $menu, ([Environment]::GetFolderPath('Desktop')) -Recurse -Filter '*.lnk' -ErrorAction SilentlyContinue | ForEach-Object {
    $link = $shell.CreateShortcut($_.FullName)
    if ("$($_.Name) $($link.TargetPath)" -like '*Roomler*') { "shortcut $($_.Name): $($link.TargetPath) $($link.Arguments)" }
  }
  Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { $_.TaskName -like 'Roomler*' } | ForEach-Object { "task $($_.TaskName): $($_.Actions.Execute)" }
  $key = ''
  foreach ($line in @(reg query HKCU /s /f $other /d 2>$null)) {
    if ($line -like 'HKEY_*') { $key = $line; continue }
    if (-not $line.Trim() -or $line -notlike "*$other*") { continue }
    $windows = $key -match '\\(Software\\(Microsoft|Classes\\Local Settings)|Control Panel\\NotifyIconSettings)\\' -and $key -notmatch '\\CurrentVersion\\(Run|RunOnce|App Paths|Uninstall)'
    if (-not $windows) { "registry ${key}: $($line.Trim())" }
  }
}
# The desktop app the daemon has fetched by now, running out of the old folder too.
# The daemon may have opened it already; then this start ends by itself.
if (Test-Path -LiteralPath "$f\roomler-desktop.exe") { Start-Process -FilePath "$f\roomler-desktop.exe" }
Start-Sleep -Seconds 10
function Get-AppState {
  $runs = @(Get-CimInstance Win32_Process -Filter "Name='roomler-desktop.exe'" -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$f\*" })
  if ($runs) { "runs out of $f, pid $($runs.ProcessId -join ' and ')" } elseif (Test-Path -LiteralPath "$f\roomler-desktop.exe") { 'does not run' } else { 'was not fetched' }
}
Write-Host "old-3: beside the package: $((Get-Others $f) -join ', '); the desktop app $(Get-AppState)"
$others = Get-Others $f; $sums = Get-OthersSums $f
# The old daemon registers the app at its start once it has fetched it. Without a network
# it has not, and then this writes the same entry.
if (-not (Get-SignInEntry)) { Set-ItemProperty -LiteralPath $runKey -Name 'Roomler Desktop' -Value "`"$f\roomler-desktop.exe`" --autostart" }
$starts = @(Get-Starts $f)
Write-Host "old-3: what starts Roomler: $($starts -join ' | ')"
foreach ($kind in 'sign-in', 'shortcut', 'task') {
  if (-not ($starts -like "$kind*$f\*")) { throw "old-3: no $kind names $f before the update, so this cell proves nothing" }
}
if (@($mine.Keys | Where-Object { $others -notcontains $_ })) { throw 'old-3: the files of the person are not there, so this cell proves nothing' }
Update 'old-3-update' $new
$up = @(Get-Daemon $f)
if ($up) { Add-Wrong "old-3-update: $($up.Name -join ' and ') still run out of $f" }
Test-Clean 'old-3-update' $f $others
if ((Get-OthersSums $f) -ne $sums) { Add-Wrong "old-3-update: what is not the package's is not as it was: $((Get-Others $f) -join ', ')" }
Write-Host "old-3-update: the desktop app $(Get-AppState)"
# Nothing the account starts Roomler by names the old folder, neither now nor once the new
# daemon has started, which fetches its own app and registers that one.
function Test-Starts([string]$label) {
  $starts = @(Get-Starts $f)
  Write-Host "${label}: what starts Roomler: $($starts -join ' | ')"
  if ($starts -like "*$f*") { Add-Wrong "${label}: the old folder is still named by: $(@($starts -like "*$f*") -join ' | ')" }
  foreach ($kind in 'shortcut', 'task') { if (-not ($starts -like "$kind*$own\*")) { Add-Wrong "${label}: no $kind names $own" } }
}
Test-Starts 'old-3-update'
Start-Process -FilePath "$own\roomlerdw.exe" -ArgumentList 'run', '--supervisor', 'task'
Start-Sleep -Seconds 60
Test-Starts 'old-3-new-daemon'
$fetched = Test-Path -LiteralPath "$own\roomler-desktop.exe"
Write-Host "old-3-new-daemon: $(@(Get-Daemon $own).Count) processes of it; its own desktop app $(if ($fetched) { 'is there' } else { 'was not fetched' }); the old one $(Get-AppState)"
if ($fetched -and (Get-SignInEntry) -ne "`"$own\roomler-desktop.exe`" --autostart") { Add-Wrong "old-3-new-daemon: at sign-in starts '$(Get-SignInEntry)'" }
Stop-All
Uninstall 'old-3-uninstall' $new
Stop-All
Remove-Item -LiteralPath $config -Recurse -Force

# 3b. A failed update leaves the old version working: its daemon, which the update stopped,
#     is back by itself. The package's own rollback steps look for the old program in the
#     default folder. The control is the same version in that folder, where they find it.
#     Each old task is registered without a config, so it has no start of its own left, and
#     then runs the daemon as at a sign-in. Nothing here starts one after the update.
#     Within 150 s of the stop, as in two-accounts.ps1: the first start comes after 60 s, and
#     the second one, after 180 s, is for a daemon that found Windows Installer still at work.
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
function Wait-Run([int]$seconds, $but) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  do {
    $run = @(Get-Runs $f | Where-Object { -not $but -or $_.CreationDate -ne $but.CreationDate })
    if ($run) { return $run[0] }
    Start-Sleep -Seconds 1
  } while ($clock.Elapsed.TotalSeconds -lt $seconds)
}
# The account's own task after an update that failed: it runs the old version in $f. Where the
# rollback could not register it again, it has to be as it was.
function Test-OwnTask([string]$label, [string]$of, [string]$was) {
  $is = Export-ScheduledTask -TaskName "Roomler-$of" -ErrorAction SilentlyContinue
  $runs = if ($is) { ([xml]$is).Task.Actions.Exec.Command }
  Write-Host "${label}: the account's own task $(if (-not $is) { 'is gone' } elseif ($is -eq $was) { 'is as it was' } else { 'was registered again' }), and runs '$runs'"
  if ($runs -ne "$f\roomlerdw.exe") { Add-Wrong "${label}: the account's own task runs '$runs', want $f\roomlerdw.exe" }
  if ($f -ne $own -and $is -ne $was) { Add-Wrong "${label}: the account's own task was changed" }
}
# Beside it, the start that an update leaves for the old version in $f: a second task of that
# account's own, with no more rights than the account has at a sign-in, that asks for nothing
# but the start of the first one. A release without it leaves none.
function Test-StartTask([string]$label, [string]$of, [switch]$None) {
  $task = Get-ScheduledTask -TaskName "Roomler start-$of" -ErrorAction SilentlyContinue
  if (-not $task) {
    Write-Host "${label}: no start task"
    if (-not $None) { Add-Wrong "${label}: the update left no start of the old version, the task 'Roomler start-<SID>'" }
    return
  }
  $is = ([xml](Export-ScheduledTask -TaskName $task.TaskName)).Task
  $info = $task | Get-ScheduledTaskInfo
  $as = $is.Principals.Principal; $run = $is.Actions.Exec
  Write-Host "${label}: the start task runs $($run.Command) $($run.Arguments), $($as.RunLevel), $($as.LogonType), at $($is.Triggers.TimeTrigger.StartBoundary -join ' and '); last $($info.LastRunTime), result $($info.LastTaskResult)"
  if ($None) { return Add-Wrong "${label}: a start task is there" }
  if ("$($run.Command) $($run.Arguments)" -ne "$f\roomlerdw.exe service start") { Add-Wrong "${label}: the start task runs '$($run.Command) $($run.Arguments)'" }
  if ($as.UserId -ne $of -or $as.RunLevel -notin $null, 'LeastPrivilege' -or $as.LogonType -ne 'InteractiveToken') { Add-Wrong "${label}: the start task does not run as the account does at a sign-in" }
}
foreach ($f in "$base\3b\Roomler", $own) {
  $chosen = $f -ne $own
  $label = if ($chosen) { 'old-3b-chosen' } else { 'old-3b-default' }
  if ($chosen) { Install-Old "$label-published" $p261 $f } else { Invoke-Msi '/i' $p261 (Join-Path $logDir "$label-published.log") '' }
  $definition = Export-ScheduledTask -TaskName "Roomler-$sid"
  if ($definition -notlike "*$f\roomlerdw.exe*" -or $definition -like '*<TimeTrigger>*') { throw "${label}: the old task does not run $f\roomlerdw.exe, or has a start of its own left, so this cell proves nothing: $definition" }
  & ([scriptblock]::Create($writeConfig))
  Start-ScheduledTask -TaskName "Roomler-$sid"
  $was = Wait-Run 60
  if (-not $was) { throw "${label}: the old task started no daemon, so this cell proves nothing" }
  $process = Get-Process -Id $was.ProcessId; $null = $process.Handle
  Start-Sleep -Seconds 15
  if ($process.HasExited -or @(Get-Runs '*').Count -ne 1) { throw "${label}: want one daemon of the old version, found $(@(Get-Runs '*').Count), so this cell proves nothing" }
  $before = Get-PackageSums $f; $path = Get-UserPath
  Update-Failing "$label-fails" $fails
  if (-not $process.WaitForExit(1000)) { throw "${label}: the update never stopped the old daemon, so this cell proves nothing" }
  $stopped = $process.ExitTime
  Write-Host "${label}: the update stopped the old daemon and ended $([int]([DateTime]::Now - $stopped).TotalSeconds) s later"
  $back = Wait-Run (150 - ([DateTime]::Now - $stopped).TotalSeconds) $was
  if ($back) {
    # One that found Windows Installer at work leaves again.
    Start-Sleep -Seconds 20
    $runs = @(Get-Runs '*')
    Write-Host "${label}: a daemon of the old version is back $([int]($back.CreationDate - $stopped).TotalSeconds) s after the stop, pid $($back.ProcessId); 20 s later run: $($runs | ForEach-Object { "$($_.ExecutablePath), pid $($_.ProcessId)" })"
    if ($runs.Count -ne 1 -or $runs[0].ProcessId -ne $back.ProcessId) { Add-Wrong "${label}: want that one daemon to run on, found $($runs.Count)" }
  } else { Add-Wrong "${label}: 150 s after the update stopped the old version's daemon, none runs" }
  if ((Get-PackageSums $f) -ne $before) { Add-Wrong "${label}: the old version is not whole: $(Get-Files $f)" }
  if ((Get-UserPath) -ne $path) { Add-Wrong "${label}: PATH was changed: $(Get-OurEntries)" }
  Test-OwnTask "$label-fails" $sid $definition
  Test-StartTask "$label-fails" $sid -None:(-not $chosen)
  # The next update goes through, and takes the start with it.
  Update "$label-update" $new
  Test-StartTask "$label-update" $sid -None
  if ($chosen -and @(Get-Daemon $f)) { Add-Wrong "$label-update: the old version's daemon runs on" }
  Test-New "$label-update"
  Stop-All
  Uninstall "$label-uninstall" $new
  Stop-All
  Remove-ItemProperty -LiteralPath $runKey -Name 'Roomler Desktop' -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath $config -Recurse -Force
}

# 4. Something still uses the old folder: all of it stays, behind the new one, and the next
#    update looks again. First its daemon, up and hung, so that the update cannot stop it.
#    Then one file, open in another program, in one way and in two others. Then nothing.
#    A folder that could not be looked into (-Unread) has not proved to be ours. Its entry is
#    not moved, and a new window goes on starting the old version: the one case in which it does.
function Test-Kept([string]$label, [string]$before, [switch]$Unread) {
  $entries = (Get-OurEntries) -join ';'
  Write-Host "${label}: PATH, ours: $entries; $f holds $((Get-Files $f).Count) files"
  if ((Get-Sums $f) -ne $before) { Add-Wrong "${label}: $f is in use, and it is not whole: $(Get-Files $f)" }
  $want = if ($Unread) { "$f\;$own\" } else { "$own\;$f\" }
  if ($entries -ne $want) { Add-Wrong "${label}: PATH has '$entries', want '$want'" }
  if (-not $Unread) { return Test-New $label }
  $window = Get-InNewWindow
  Write-Host "${label}: in a new window: $window"
  if ($window -notlike "$f\roomler.exe *0.4.261*") { Add-Wrong "${label}: a new window starts '$window', want the old version" }
}
Add-Type -Namespace Smoke -Name Native -MemberDefinition '[DllImport("ntdll.dll")] public static extern int NtSuspendProcess(IntPtr process);'
$f = "$base\4\Roomler"
Install-Old 'old-4-published' $p261 $f
$hung = @(Start-OldDaemon 'old-4' | ForEach-Object { Get-Process -Id $_.ProcessId })
foreach ($p in $hung) { if ([Smoke.Native]::NtSuspendProcess($p.Handle)) { throw "old-4: pid $($p.Id) was not suspended" } }
$before = Get-Sums $f; $others = Get-Others $f
Update 'old-4-hung' $new
$still = @(Get-Daemon $f)
if ($still.Count -lt $hung.Count) { throw "old-4-hung: only $($still.Count) of $($hung.Count) old processes are left, so this cell proves nothing" }
Test-Kept 'old-4-hung' $before
# Without the config, a start of the new daemon ends at once and holds none of its files.
Remove-Item -LiteralPath $config -Recurse -Force
foreach ($p in $hung) { $p.Kill(); $null = $p.WaitForExit(10000) }

$open = [IO.File]::Open("$f\wintun.dll", 'Open', 'Read', 'Read')
try { Update 'old-4-open' $next; Test-Kept 'old-4-open' $before } finally { $open.Close() }

# Our program never waits long for another program that has a file open: the step has 60 s,
# and its launcher answers after 90 s, for which the step is suspended here, once it has
# come to the file and not before: a step suspended on its way there shows nothing. After
# 150 s the cell closes the file itself, which is a failure.
Add-Type -TypeDefinition @'
using System; using System.ComponentModel; using System.Runtime.InteropServices; using System.Threading;
namespace Smoke {
  public sealed class Busy : IDisposable {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr security, uint how, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(IntPtr file, uint code, IntPtr ask, int askLength, IntPtr answer, int answerLength, IntPtr got, IntPtr overlapped);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    readonly ManualResetEvent answered = new ManualResetEvent(false);
    readonly IntPtr memory = Marshal.AllocHGlobal(256);
    readonly DateTime since = DateTime.UtcNow;
    readonly Timer timer;
    IntPtr file;
    public bool Late { get; private set; }
    public string Asked { get; private set; }
    public DateTime AskedAt { get; private set; }
    public Busy(string path, int seconds, int level) {
      for (int i = 0; i < 256; i++) Marshal.WriteByte(memory, i, 0);
      file = CreateFileW(path, 0x80000000, 7, IntPtr.Zero, 3, 0x40000000, IntPtr.Zero);
      if (file == new IntPtr(-1)) throw new Win32Exception();
      Marshal.WriteInt16(memory, 0, 1); Marshal.WriteInt16(memory, 2, 12); Marshal.WriteInt32(memory, 4, level); Marshal.WriteInt32(memory, 8, 1);
      Marshal.WriteIntPtr(memory, 128 + 24, answered.SafeWaitHandle.DangerousGetHandle());
      bool done = DeviceIoControl(file, 0x90240, memory, 12, memory + 64, 24, IntPtr.Zero, memory + 128);
      int error = Marshal.GetLastWin32Error();
      if (done || error != 997) throw new Win32Exception(error, "the file is not as the cell wants it: " + error);
      ThreadPool.RegisterWaitForSingleObject(answered, (s, late) => Note(), null, -1, true);
      timer = new Timer(s => { Late = file != IntPtr.Zero; Dispose(); }, null, seconds * 1000, -1);
    }
    void Note() {
      lock (gate) {
        if (file == IntPtr.Zero || Asked != null) return;
        AskedAt = DateTime.UtcNow;
        Asked = String.Format("the step came to it after {0:n0} s", (DateTime.UtcNow - since).TotalSeconds);
      }
    }
    readonly object gate = new object();
    public void Dispose() {
      lock (gate) {
        if (file == IntPtr.Zero) return;
        CloseHandle(file); file = IntPtr.Zero;
      }
      if (timer != null) timer.Dispose();
    }
  }
}
'@
function Update-Busy([string]$label, [string]$msi, [string]$file, [int]$most, [int]$Level = 7, [switch]$Suspended) {
  $busy = [Smoke.Busy]::new("$f\$file", 150, $Level)
  $watch = if ($Suspended) {
    Start-ThreadJob {
      $busy = $using:busy
      $end = [DateTime]::UtcNow.AddSeconds(150)
      while ([DateTime]::UtcNow -lt $end -and -not $step) {
        $step = Get-CimInstance Win32_Process -Filter "Name='roomlerd.exe'" | Where-Object { $_.CommandLine -like '*clean-old-folder*' } | Select-Object -First 1
        if (-not $step) { Start-Sleep -Milliseconds 50 }
      }
      if (-not $step) { return 'the step was never seen' }
      $p = Get-Process -Id $step.ProcessId
      $handle = $p.Handle
      $seen = [DateTime]::UtcNow
      while (-not $busy.Asked -and -not $p.HasExited -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 20 }
      if (-not $busy.Asked) { return 'the step was seen and never came to the file' }
      if ([Smoke.Native]::NtSuspendProcess($handle)) { return 'the step was not suspended' }
      'the step was seen {0:n0} ms before it came to the file, and suspended {1:n0} ms after' -f ($busy.AskedAt - $seen).TotalMilliseconds, ([DateTime]::UtcNow - $busy.AskedAt).TotalMilliseconds
      if ($p.WaitForExit([int][Math]::Max(1, ($end - [DateTime]::UtcNow).TotalMilliseconds))) { return 'ended' }
      $p.Kill(); 'the step was ended by this cell'
    }
  }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  try { Update $label $msi } finally { $took = [int]$clock.Elapsed.TotalSeconds; $busy.Dispose() }
  Write-Host "${label}: $took s with $file open in another program: $(if ($busy.Asked) { $busy.Asked } else { 'the step never came to it' })"
  if (-not $busy.Asked) { throw "${label}: the step never came to $file, so this cell proves nothing" }
  if ($busy.Late) { Add-Wrong "${label}: the update did not end within 150 s" }
  elseif ($took -gt $most) { Add-Wrong "${label}: the update took $took s, want at most $most s" }
  if ($watch) {
    $end = @(Receive-Job $watch -Wait -AutoRemoveJob)
    Write-Host "${label}: the suspended step: $($end -join '; ')"
    if ($end[-1] -ne 'ended') { Add-Wrong "${label}: $($end -join '; ')" }
    if ($took -lt 85) { Add-Wrong "${label}: the update took $took s, so the step was not held for its launcher's 90 s" }
  }
  $answer = @(Select-String -LiteralPath (Join-Path $logDir "$label.log") -SimpleMatch 'CustomAction CleanOldFolder returned')
  if ($answer) { Add-Wrong "${label}: the step did not answer 0: $($answer[0].Line)" }
}
# Where the step reads it, for its signature. Then the same, with the step suspended. Then
# where it looks whether the files are in use.
Update-Busy 'old-4-read' $kept[0] 'roomlerd.exe' 50
Test-Kept 'old-4-read' $before -Unread
if ($script:said -notlike "*$f\ is left as it is: another program has roomlerd.exe open; its entry in PATH was not moved, so a new window can still start the old version*") { Add-Wrong 'old-4-read: the line in the log does not say that the entry was left' }
Update-Busy 'old-4-stuck' $kept[1] 'roomlerd.exe' 110 -Suspended
Test-Kept 'old-4-stuck' $before -Unread
Update-Busy 'old-4-delete' $kept[2] 'wintun.dll' 80
Test-Kept 'old-4-delete' $before
# Where it deletes, half way through. A new window starts the new version all the same.
Update-Busy 'old-4-half' $kept[3] 'msvcp140.dll' 50 -Level 3
$left = Get-Files $f
Write-Host "old-4-half: PATH, ours: $((Get-OurEntries) -join ';'); $f holds $($left -join ', ')"
if ($left -notcontains 'roomlerd.exe' -or $left -contains 'wintun.dll') { Add-Wrong "old-4-half: want the folder half empty, and roomlerd.exe there to prove it: $($left -join ', ')" }
if (((Get-OurEntries) -join ';') -ne "$own\;$f\") { Add-Wrong "old-4-half: PATH has '$(Get-OurEntries)', want the new folder and then $f\" }
Test-New 'old-4-half'
if ($script:said -notlike '*its entry is behind the new one in PATH*') { Add-Wrong 'old-4-half: the line in the log does not say where the entry is' }

# Nothing is in use any more: the next update takes the files. PATH also names a link
# to a shared folder that does not answer (an address of RFC 5737's, which is nobody's), in
# the form the package writes. It is not followed: asking the network takes some 20 s.
$link = "$base\link"
cmd /d /c mklink /D $link '\\192.0.2.1\share' | Out-Null
Set-UserPath (@("$link\") + ((Get-UserPath) -split ';'))
Update 'old-4-later' $later
Set-UserPath ((Get-UserPath) -split ';' | Where-Object { $_ -ne "$link\" })
cmd /d /c rmdir $link | Out-Null
Write-Host "old-4-later: with a link to a shared folder in PATH the step took $script:stepMs ms"
if ($null -eq $script:stepMs -or $script:stepMs -gt 10000) { Add-Wrong "old-4-later: the step took '$script:stepMs' ms, so it followed the link" }
Test-Clean 'old-4-later' $f $others
Uninstall 'old-4-uninstall' $later

# 5. Another account, no administrator, with a folder of its own choosing in its profile.
$two = New-Person 'smoke-5330'
$own2 = "$env:SystemDrive\Users\$($two.Name)\AppData\Local\Programs\Roomler"
# As that account: one run of msiexec, and then what the account has: its PATH, a new
# window of its own, and the step's last line.
$theirLogs = "$base\logs"
New-Item -ItemType Directory -Path $theirLogs -Force | Out-Null
icacls $theirLogs /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
function Start-Theirs([string]$label, [string]$verb, [string]$msi, [string]$props) {
  $run = if ($verb) { "`$p = Start-Process msiexec.exe -ArgumentList '$verb `"$msi`" /qn /norestart /l*v `"$theirLogs\$label.log`" $props' -Wait -PassThru; if (`$p.ExitCode) { exit `$p.ExitCode }" }
  Invoke-As $two $label "$run`n$see"
}
$see = @'
$mine = [Environment]::GetEnvironmentVariable('PATH', 'User')
Write-Output ('PATH ' + (@($mine -split ';' | Where-Object { $_ -like '*Roomler*' }) -join ';'))
$env:PATH = [Environment]::GetEnvironmentVariable('PATH', 'Machine') + ';' + $mine
$first = @(cmd /d /c where roomler)[0]
Write-Output ('WINDOW ' + $first + ' ' + $(if ($first) { & $first --version | Select-Object -First 1 }))
Get-ChildItem "$env:LOCALAPPDATA\roomler\roomler\data\logs" -Filter 'roomlerd.log*' -ErrorAction SilentlyContinue |
  Get-Content | Where-Object { $_ -like '*clean-old-folder: *' } | Select-Object -Last 1
exit 0
'@
function Test-Theirs([string]$label, $r, [string]$path, [string]$window) {
  if ($r.Exit -ne 0) { Add-Wrong "${label}: exited $($r.Exit)" }
  foreach ($line in "PATH $path", "WINDOW $window") {
    if ($r.Text -notmatch "(?m)^$([regex]::Escape($line))\r?$") { Add-Wrong "${label}: the other account has no line '$line'" }
  }
}
$policyWas = Enable-UserInstalls
try {
  $f = "$env:SystemDrive\Users\$($two.Name)\tools\Roomler"
  $r = Start-Theirs 'old-5-published' '/i' $p261 "APPLICATIONFOLDER=$f"
  if ($r.Exit -ne 0 -or $r.Text -notlike "*PATH $f\*" -or (Get-Files $f).Count -ne $package.Count) { throw 'old-5-published: the package is not in the folder it was given, so this cell proves nothing' }
  $r = Start-Theirs 'old-5-update' '/i' $new ''
  Test-Theirs 'old-5-update' $r "$own2\" "$own2\roomler.exe $says"
  if (Test-Path -LiteralPath $f) { Add-Wrong "old-5-update: $f is still there, with '$(Get-Files $f)'" }
  $null = Start-Theirs 'old-5-uninstall' '/x' $new ''

  # 6. One folder for two accounts, where each may change what the other wrote. The update
  #    of one leaves the files, as the other's Roomler can be the one there, and its own
  #    entry behind the new one. The other's own update then finds nobody else's, and takes
  #    the files. The first account keeps an entry for a folder that is gone.
  $f = "$base\6\Roomler"
  New-Item -ItemType Directory -Path "$base\6" | Out-Null
  icacls "$base\6" /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
  $r = Start-Theirs 'old-6-theirs' '/i' $p261 "APPLICATIONFOLDER=$f"
  Install-Old 'old-6-ours' $p261 $f
  $before = Get-Sums $f
  Update 'old-6-update' $new
  if ((Get-Sums $f) -ne $before) { Add-Wrong "old-6-update: $f can be another account's, and it is not whole: '$(Get-Files $f)'" }
  Write-Host "old-6-update: PATH, ours: $((Get-OurEntries) -join ';')"
  if (((Get-OurEntries) -join ';') -ne "$own\;$f\") { Add-Wrong "old-6-update: PATH has '$(Get-OurEntries)', want the new folder and then $f\" }
  if ($script:said -notlike '*its files stay, as another account may use them; its entry is behind the new one in PATH*') { Add-Wrong 'old-6-update: the log does not say that the files and the entry stay' }
  Test-New 'old-6-update'
  $r = Start-Theirs 'old-6-still-theirs' '' '' ''
  Test-Theirs 'old-6-still-theirs' $r "$f\" "$f\roomler.exe roomler 0.4.261"
  $r = Start-Theirs 'old-6-theirs-update' '/i' $new ''
  Test-Theirs 'old-6-theirs-update' $r "$own2\" "$own2\roomler.exe $says"
  if (Test-Path -LiteralPath $f) { Add-Wrong "old-6-theirs-update: $f is still there, with '$(Get-Files $f)'" }
  Test-New 'old-6-theirs-update'
  Set-UserPath ((Get-UserPath) -split ';' | Where-Object { $_ -ne "$f\" })
  $null = Start-Theirs 'old-6-theirs-uninstall' '/x' $new ''
  Uninstall 'old-6-uninstall' $new

  # 7. 3b for an account that is no administrator; one more, since a failed update stays
  #    in that account's list (#5348). Windows runs such a task only while its account is
  #    signed in, which this one is not, so what is read is the start that the failed
  #    update leaves, and not a daemon that is back.
  $two = New-Person 'smoke-5330-7'
  $own2 = "$env:SystemDrive\Users\$($two.Name)\AppData\Local\Programs\Roomler"
  $f = "$env:SystemDrive\Users\$($two.Name)\tools\Roomler"
  $r = Start-Theirs 'old-7-published' '/i' $p261 "APPLICATIONFOLDER=$f"
  if ($r.Exit -ne 0 -or $r.Text -notlike "*PATH $f\*") { throw 'old-7-published: the package is not in the folder it was given, so this cell proves nothing' }
  $null = Invoke-As $two 'old-7-daemon' "$writeConfig`nStart-Process '$f\roomlerdw.exe' -ArgumentList 'run', '--supervisor', 'task' -WindowStyle Hidden`nStart-Sleep 30"
  if (@(Get-Runs $f).Count -ne 1) { throw "old-7-daemon: want one daemon out of $f, found $(@(Get-Runs $f).Count), so this cell proves nothing" }
  $before = Get-PackageSums $f
  $definition = Export-ScheduledTask -TaskName "Roomler-$($two.Sid)"
  $r = Start-Theirs 'old-7-fails' '/i' $fails ''
  if ($r.Exit -ne 1603) { throw "CONTROL FAILED: the update that has to fail exited $($r.Exit)" }
  if (@(Get-Runs $f)) { throw 'old-7-fails: the update never stopped the old daemon, so this cell proves nothing' }
  if ((Get-PackageSums $f) -ne $before) { Add-Wrong "old-7-fails: the old version is not whole: $(Get-Files $f)" }
  Test-OwnTask 'old-7-fails' $two.Sid $definition
  Test-StartTask 'old-7-fails' $two.Sid
  $r = Start-Theirs 'old-7-update' '/i' $next ''
  Test-Theirs 'old-7-update' $r "$own2\" "$own2\roomler.exe $says"
  Test-StartTask 'old-7-update' $two.Sid -None
} finally {
  Stop-All
  Restore-UserInstalls $policyWas
  Copy-Item "$theirLogs\*.log" $logDir -ErrorAction SilentlyContinue
}
Remove-Item -LiteralPath $base -Recurse -Force -ErrorAction SilentlyContinue

if ($wrong) { throw "#5330: $($wrong -join ' | ')" }
Write-Host 'OK: an update takes the older package out of a folder chosen by hand, a failed one leaves it whole and its daemon running, and what is somebody else''s stays'
