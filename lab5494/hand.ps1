# Throwaway (#5494, first and second box). A per-User upgrade by hand with administrator
# rights, with windows and somebody at the screen, the installed daemon running. The old
# roomlerd.exe is held for a moment as it is removed. The same cells for the published pair
# (red), for a test build of the branch (green), and for that build with its two steps
# switched off (the mutant).
param([string]$Before = '266', [string]$Old = '267', [string]$New = '268', [int]$Green = 6, [string]$Plan = '')
. "$PSScriptRoot\common.ps1"
Write-Host "BAR by hand, with administrator rights and windows, per User. Fixed before any reading:"
Write-Host "BAR red: published 0.4.$Before to published 0.4.$Old. green: published 0.4.$Old to the test build of part 1. mutant: that test build with SpareInstalledFiles and DropNeedlessRestart never run"
Write-Host 'BAR a run counts only where the old daemon ran before it, the new file is at the path and, for a hold, the delete of the old file was left to the next start (Info 1903); else VOID, made again (four voids at most in a job)'
Write-Host 'BAR moment, red and mutant: exit 3010, a question for a restart, and a delete of the NEW roomlerd.exe waits. If not, the green rows prove nothing'
Write-Host 'BAR moment, green: exit 0, no question for a restart, no delete of the new roomlerd.exe waits, in every run'
Write-Host 'BAR control (nothing held), green: exit 0, no question for a restart, nothing new waits'
Write-Host 'BAR end (held to the end), green: exit 3010, a question for a restart, and a copy that goes onto the path waits'
Write-Host 'BAR end, red: the control for the rows held to the end. Read there too, for both: which of our programs run, up to 240 s after the end'
Write-Host 'BAR not read here: a real restart. A hosted runner does not come back from one.'
Show-Machine
$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
Write-Host "RIGHTS this script, which starts msiexec: administrator $($me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))"
$msi = @{ $Before = Get-Package $Before 'user'; $Old = Get-Package $Old 'user'; $New = Get-Package $New 'user' }
Write-Host "PACKAGES red: $($called[$Before]) to $($called[$Old]); green and mutant: $($called[$Old]) to $($called[$New])"
$folder = "$env:LOCALAPPDATA\Programs\Roomler"; $exe = Join-Path $folder 'roomlerd.exe'
$cfg = Join-Path $env:APPDATA 'roomler\roomler\config\config.toml'
$data = "$env:LOCALAPPDATA\roomler\roomler"
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
Copy-Item -LiteralPath $msi[$New] -Destination (Join-Path $work 'mutant.msi'); $msi['mutant'] = Join-Path $work 'mutant.msi'
(Get-Item -LiteralPath $msi['mutant']).IsReadOnly = $false
$wi = New-Object -ComObject WindowsInstaller.Installer
$db = $wi.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $wi, @([string]$msi['mutant'], 1))
foreach ($line in 'SpareInstalledFiles', 'DropNeedlessRestart' | ForEach-Object { "UPDATE ``InstallExecuteSequence`` SET ``Condition``='0' WHERE ``Action``='$_'" }) {
  $view = $db.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $db, @([string]$line))
  [void]$view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null); [void]$view.GetType().InvokeMember('Close', 'InvokeMethod', $null, $view, $null)
}
[void]$db.GetType().InvokeMember('Commit', 'InvokeMethod', $null, $db, $null)
Remove-Variable view, db, wi; [GC]::Collect(); [GC]::WaitForPendingFinalizers()

function Clear-Device([string]$label) {
  Get-Process roomlerd, roomlerdw, roomler-desktop -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Get-ItemProperty 'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue | Where-Object DisplayName -like 'Roomler*' | ForEach-Object { $null = Invoke-Quiet "$label-x" "/x $($_.PSChildName)" }
  Get-Process roomlerd, roomlerdw, roomler-desktop -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 500
  Restore-Lists
  Remove-Item -LiteralPath $folder, $data, (Split-Path -Parent $cfg) -Recurse -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $exe) { throw "${label}: $exe is still there" }
}
function Get-Which { if (-not (Test-Path -LiteralPath $exe)) { return 'no file' }; $h = (Get-FileHash -LiteralPath $exe).Hash; foreach ($v in $Before, $Old, $New) { if ($h -eq $payload["$v-user"]) { return $v } }; $h.Substring(0, 12) }
function Get-Daemon { @(Get-CimInstance Win32_Process -Filter "Name='roomlerd.exe'" -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -eq $exe -and $_.CommandLine -match ' run( |$)' }) }
function Wait-Daemon([int]$seconds, [int[]]$not = @()) {
  $clock = [Diagnostics.Stopwatch]::StartNew(); $steady = 0
  while ($clock.Elapsed.TotalSeconds -lt $seconds) {
    $d = @(Get-Daemon | Where-Object { $not -notcontains $_.ProcessId })
    if ($d) { $steady++; if ($steady -ge 3) { return $d[0] } } else { $steady = 0 }
    Start-Sleep -Seconds 1
  }
}
$n = 0
function Invoke-Cell([string]$pair, [string]$kind) {
  $script:n++; $label = "$pair-$kind-$n"
  $from, $to, $file = switch ($pair) { 'red' { $Before, $Old, $msi[$Old] } 'green' { $Old, $New, $msi[$New] } 'mutant' { $Old, $New, $msi['mutant'] } }
  Clear-Device $label
  $null = Invoke-Quiet "$label-old" "/i `"$($msi[$from])`""
  if ((Get-Which) -ne $from) { throw "${label}: the old package did not put its roomlerd.exe there" }
  Get-Process roomlerd, roomlerdw -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  New-Item -ItemType Directory -Force -Path (Split-Path -Parent $cfg) | Out-Null
  $id = '0' * 23
  'server_url = "http://127.0.0.1:9"', 'agent_token = "none"', "agent_id = `"${id}1`"", "tenant_id = `"${id}2`"", 'machine_id = "smoke"', 'machine_name = "smoke"', 'auto_update = false' | Set-Content -LiteralPath $cfg -Encoding ascii
  $action = (Get-ScheduledTask -TaskName "Roomler-$sid").Actions[0]
  Start-Process -FilePath $action.Execute.Trim('"') -ArgumentList $action.Arguments
  $d = Wait-Daemon 40
  $was = [System.Collections.Generic.List[string]]@(Get-AllPending)
  $log = Join-Path $raw "$label.log"; $said = Join-Path $raw "$label.asked.txt"; $flag = Join-Path $raw "$label.hold.txt"
  $person = Start-Helper (Join-Path $work "$label.person") "person `"$said`" `"$(Join-Path $work "$label.person")`""
  $holder = if ($kind -ne 'control') { Start-Helper $flag "hold `"$exe`" `"$flag`" `"$log`" `"$raw\none`" $kind" }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process msiexec.exe -ArgumentList "/i `"$file`" /l*v! `"$log`"" -PassThru; $null = $p.Handle
  $ended = $p.WaitForExit(240000); $exit = if ($ended) { $p.ExitCode } else { $p.Kill(); 'none in 240 s' }
  $secs = [int]$clock.Elapsed.TotalSeconds
  Stop-Helper $holder; Stop-Helper $person
  if ($holder) { Get-Content -LiteralPath $flag | ForEach-Object { Write-Host "${label}: the other program: $_" } }
  $lines = @(Get-Content -LiteralPath $log); $asked = @(Get-Content -LiteralPath $said)
  $came = @(foreach ($op in Get-AllPending) { if (-not $was.Remove($op)) { $op } })
  $our = @(Get-OurLines $lines); $removal = Get-Removal $lines; $at = Get-Which
  $asked | ForEach-Object { Write-Host "${label}: the person saw: $_" }
  $our | ForEach-Object { Write-Host "${label}: our steps: $_" }
  $came | ForEach-Object { Write-Host "${label}: new, waits for the next start: $_" }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $up = Wait-Daemon $(if ($kind -eq 'end') { 240 } else { 60 }) @(if ($d) { $d.ProcessId })
  if ($kind -eq 'end') {
    $now = @(Get-CimInstance Win32_Process -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$folder\*" })
    Write-Host "${label}: $([int]$clock.Elapsed.TotalSeconds) s after the end: $(if ($now) { ($now | ForEach-Object { "$($_.Name) $($_.ProcessId)$(if ($d -and $_.ProcessId -eq $d.ProcessId) { ', the daemon from before' }) since $($_.CreationDate.ToUniversalTime().ToString('HH:mm:ss')): $($_.CommandLine -replace [regex]::Escape($env:LOCALAPPDATA), '%LOCALAPPDATA%')" }) -join '; ' } else { 'none of our programs runs' })"
    Get-ChildItem -LiteralPath $folder -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "${label}: in the folder: $($_.Name) $($_.VersionInfo.ProductVersion)" }
    $t = Get-ScheduledTask -TaskName "Roomler-$sid" -ErrorAction SilentlyContinue
    Write-Host "${label}: its task: $(if ($t) { $i = $t | Get-ScheduledTaskInfo; "$($t.State), last run $($i.LastRunTime.ToUniversalTime().ToString('HH:mm:ss')), last result $($i.LastTaskResult)" } else { 'gone' })"
    Get-ChildItem $data -Recurse -File -Include *.log* -ErrorAction SilentlyContinue | ForEach-Object { $n2 = $_.Name; Get-Content -LiteralPath $_.FullName -Tail 12 | ForEach-Object { Write-Host "${label}: ${n2}: $($_ -replace [regex]::Escape($env:LOCALAPPDATA), '%LOCALAPPDATA%')" } }
  }
  $why = @(
    if (-not $d) { 'the old daemon did not run' }
    if ($kind -ne 'end' -and $at -ne $to) { "at the path: $at" }
    if ($kind -ne 'control' -and $removal -ne 'left to the next start') { "the hold made no such run (the old file: $removal)" }
  )
  $row = [pscustomobject]@{
    Run = $label; Exit = $exit; Seconds = $secs; AskedForRestart = @($asked | Where-Object { $_ -match 'restart' -and $_ -match 'Yes' }).Count; Asked = $asked.Count
    OldFile = $removal; AtPath = $at; DeleteWaits = [bool]@($came | Where-Object { $_ -like "*$exe -> (delete)" }).Count
    CopyWaits = [bool]@($came | Where-Object { $_ -like "* -> *$exe" }).Count; New = $came.Count
    Dropped = [bool]@($our -match '^spare: dropped the delete of .*roomlerd\.exe').Count; Daemon = $(if ($up) { (Get-Item -LiteralPath $up.ExecutablePath).VersionInfo.ProductVersion } else { 'none' }); Void = $why -join '; '
  }
  $good = switch ("$(if ($pair -eq 'green') { 'green' } else { 'red' })-$kind") {
    'red-moment' { $exit -eq 3010 -and $row.AskedForRestart -ge 1 -and $row.DeleteWaits }
    'green-moment' { $exit -eq 0 -and $row.AskedForRestart -eq 0 -and -not $row.DeleteWaits -and $row.Dropped }
    'green-control' { $exit -eq 0 -and $row.AskedForRestart -eq 0 -and $came.Count -eq 0 }
    'red-end' { $exit -eq 3010 -and $row.AskedForRestart -ge 1 -and $row.CopyWaits }
    'green-end' { $exit -eq 3010 -and $row.AskedForRestart -ge 1 -and $row.CopyWaits }
  }
  $row | Add-Member AsTheBar ([bool]$good)
  Write-Host "READING ${label}, $($called[$from]) to $($called[$to])$(if ($pair -eq 'mutant') { ' with its two steps off' }): $(if ($row.Void) { "VOID: $($row.Void)" } else { "$(if ($good) { 'as the bar says' } else { 'NOT AS THE BAR SAYS' }): exit $exit after $secs s; asked for a restart: $($row.AskedForRestart); a delete of the NEW roomlerd.exe waits: $(if ($row.DeleteWaits) { 'YES' } else { 'no' }); taken out by our step: $($row.Dropped); a copy onto the path waits: $($row.CopyWaits); daemon after it: $($row.Daemon)" })"
  $row
}
$cells = if ($Plan) { $Plan -split ' ' } else { @('red-moment', 'red-moment') + @('green-moment') * $Green + @('green-control', 'green-control', 'green-end', 'green-end', 'mutant-moment', 'mutant-moment') }
$voids = 0
foreach ($cell in $cells) {
  $pair, $kind = $cell -split '-'
  do { $row = Invoke-Cell $pair $kind; $results.Add($row); if ($row.Void) { $voids++ } } while ($row.Void -and $voids -le 4)
}
Clear-Device 'last'
$results | Format-Table -AutoSize -Wrap | Out-String -Width 280 | Write-Host
$results | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $raw 'results.json')
$cells | Select-Object -Unique | ForEach-Object {
  $cell = $_; $these = @($results | Where-Object { -not $_.Void -and $_.Run -like "$cell-*" })
  Write-Host "END ${cell}: $($these.Count) counted; as the bar says $(@($these | Where-Object AsTheBar).Count); a delete of the new roomlerd.exe waits in $(@($these | Where-Object DeleteWaits).Count); exits $((@($these | ForEach-Object Exit) | Group-Object | ForEach-Object { "$($_.Name) x$($_.Count)" }) -join ', '); asked for a restart in $(@($these | Where-Object { $_.AskedForRestart }).Count)"
}
Write-Host "END voids $voids"
if (@($results | Where-Object { -not $_.Void -and -not $_.AsTheBar }) -or $voids -gt 4) { exit 1 }
