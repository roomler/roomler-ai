# Throwaway (#5494, third box). An upgrade by hand, with windows, by a person who is no
# administrator: a made-up account of its own, signed in to a session of its own. Published
# packages. What does that person have after the failed upgrade?
param([string]$Old = '266', [string]$New = '267', [Parameter(Mandatory)][string]$Cells)
. "$PSScriptRoot\common.ps1"
Write-Host "BAR pair 0.4.$Old to 0.4.$New, per User, cells $Cells. Fixed before any reading:"
Write-Host 'BAR every cell has a new account that is no administrator, signed in to a session of its own; the old version is installed by it, and its own task starts the daemon. A cell without that is VOID'
Write-Host 'BAR hand, moment: read, whatever comes. A WORKING PROGRAM IS LEFT = all files of one version are at the path, roomler --version answers, and the daemon runs, or its task is there and starts it'
Write-Host 'BAR stopped (control, the daemon stopped by hand first) and fix*: exit 0, no question but the list of programs to close, the new file at the path, launcher and daemon of the new version run'
Write-Host 'BAR not read here: a real restart, and a client edition of Windows'
Show-Machine
$oldMsi = Get-Package $Old 'user'; $newMsi = Get-Package $New 'user'
$share = 'C:\lab5494'; New-Item -ItemType Directory -Path $share -Force | Out-Null
icacls $share /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
Copy-Item -LiteralPath $oldMsi, $newMsi, $tools, "$PSScriptRoot\there.ps1" -Destination $share
$oldMsi = Join-Path $share (Split-Path -Leaf $oldMsi); $newMsi = Join-Path $share (Split-Path -Leaf $newMsi); $holder = Join-Path $share (Split-Path -Leaf $tools)
$names = 'LICENSE.txt', 'README.txt', 'msvcp140.dll', 'roomler.exe', 'roomlerd.exe', 'roomlerdw.exe', 'vcruntime140.dll', 'vcruntime140_1.dll', 'wintun.dll'

# The published new package with ONE step more: the old launcher asks its daemon to leave
# before the old version is removed. Only in an upgrade with windows.
function New-Fixed {
  $path = Join-Path $share 'fixed.msi'
  if (Test-Path -LiteralPath $path) { return $path }
  Copy-Item -LiteralPath $newMsi -Destination $path; (Get-Item -LiteralPath $path).IsReadOnly = $false
  $wi = New-Object -ComObject WindowsInstaller.Installer
  $db = $wi.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $wi, @([string]$path, 1))
  foreach ($sql in "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=1505 WHERE ``Action``='RemoveExistingProducts'",
                   "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=1504 WHERE ``Action``='InstallExecute'",
                   "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('StopOldDaemonFirst', 1106, 'roomlerdw_exe', 'service stop --for-upgrade')",
                   "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('StopOldDaemonFirst', 'WIX_UPGRADE_DETECTED AND UILevel > 2', 1503)") {
    $view = $db.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $db, @($sql))
    [void]$view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null); [void]$view.GetType().InvokeMember('Close', 'InvokeMethod', $null, $view, $null)
  }
  [void]$db.GetType().InvokeMember('Commit', 'InvokeMethod', $null, $db, $null)
  Remove-Variable view, db, wi; [GC]::Collect(); [GC]::WaitForPendingFinalizers()
  Write-Host 'NOTE fixed.msi: the published package with one step more, StopOldDaemonFirst (1503, deferred, as the person); its signature is broken by that'
  $path
}

# --- the account, signed in ---
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Installer'
if (-not (Test-Path $policy)) { New-Item -Path $policy -Force | Out-Null }
Set-ItemProperty -Path $policy -Name DisableMSI -Value 0 -Type DWord   # a server edition refuses a person's install, a client edition does not
Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' -Name fDenyTSConnections -Value 0 -Type DWord
$client = 'HKCU:\Software\Microsoft\Terminal Server Client'; if (-not (Test-Path $client)) { New-Item -Path $client -Force | Out-Null }
Set-ItemProperty $client -Name AuthenticationLevelOverride -Value 0 -Type DWord
$creds = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CredentialsDelegation'
foreach ($rule in 'AllowSavedCredentials', 'AllowSavedCredentialsWhenNTLMOnly') {
  New-Item -Path "$creds\$rule" -Force | Out-Null
  Set-ItemProperty $creds -Name $rule -Value 1 -Type DWord; Set-ItemProperty $creds -Name "ConcatenateDefaults_$rule" -Value 1 -Type DWord
  Set-ItemProperty "$creds\$rule" -Name 1 -Value 'TERMSRV/*'
}
Start-Service TermService
function Save-Screen([string]$label) {
  try {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
    [System.Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size); $bmp.Save((Join-Path $raw "$label.png"))
  } catch { Write-Host "no picture of the screen: $($_.Exception.Message)" }
}
$script:count = 0
function New-SignedIn {
  $script:count++; $name = "lab-person-$($script:count)"
  $password = 'aA1!' + [guid]::NewGuid().ToString('N').Substring(0, 20)
  $user = New-LocalUser -Name $name -Password (ConvertTo-SecureString $password -AsPlainText -Force) -PasswordNeverExpires
  Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $name; Add-LocalGroupMember -SID 'S-1-5-32-555' -Member $name
  Set-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -Name lab -Value "powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File $share\there.ps1 $share $name"
  & cmdkey.exe "/generic:TERMSRV/127.0.0.2" "/user:$env:COMPUTERNAME\$name" "/pass:$password" | Out-Null
  $m = Start-Process mstsc.exe -ArgumentList '/v:127.0.0.2', '/w:1024', '/h:768' -PassThru
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while (-not (Test-Path "$share\$name.ready") -and $clock.Elapsed.TotalSeconds -lt 150) { Start-Sleep -Milliseconds 500 }
  if (-not (Test-Path "$share\$name.ready")) { Save-Screen "$name-no-session"; & quser.exe 2>&1 | Out-Host; throw "$name did not get a session within 150 s" }
  Start-Sleep -Seconds 1
  Write-Host "ACCOUNT ${name}: $((Get-Content "$share\$name.ready") -join ' ') after $([int]$clock.Elapsed.TotalSeconds) s"
  $home2 = (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$($user.SID.Value)").ProfileImagePath
  [pscustomobject]@{ Name = $name; Sid = $user.SID.Value; Rdp = $m; Folder = "$home2\AppData\Local\Programs\Roomler"; Cfg = "$home2\AppData\Roaming\roomler\roomler\config\config.toml"; N = 0 }
}
function Close-Session($who) {
  $s = (& quser.exe 2>$null | Where-Object { $_ -match "^\W*$($who.Name)\s" }) -replace '^\W*\S+\s+(\S+\s+)?(\d+)\s+\S+.*$', '$2'
  if ($s -match '^\d+$') { & logoff.exe $s 2>&1 | Out-Null }
  Start-Sleep -Seconds 2; if (-not $who.Rdp.HasExited) { $who.Rdp.Kill() }
  $global:LASTEXITCODE = 0
}
# $command in the session of $who; what it wrote.
function Invoke-There($who, [string]$command, [int]$seconds = 120, [switch]$NoWait) {
  $who.N++; $file = "$share\$($who.Name)-$($who.N).ps1"
  Set-Content -LiteralPath $file -Value $command -Encoding ascii; Set-Content -LiteralPath "$file.go" -Value go
  if ($NoWait) { return $file }
  Wait-There $file $seconds
}
function Wait-There([string]$file, [int]$seconds) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while (-not (Test-Path "$file.done")) { if ($clock.Elapsed.TotalSeconds -gt $seconds) { throw "$(Split-Path -Leaf $file) did not end within $seconds s" }; Start-Sleep -Milliseconds 200 }
  @(Get-Content -LiteralPath "$file.out")
}

# --- what the person has ---
function Get-Theirs($who) { @(Get-CimInstance Win32_Process -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$($who.Folder)\*" -and $_.Name -like 'roomlerd*' } | Sort-Object CreationDate) }
function Get-Which([string]$path) { if (-not (Test-Path -LiteralPath $path)) { return 'no file' }; $h = (Get-FileHash -LiteralPath $path).Hash; if ($h -eq $payload["$New-user"]) { 'new' } elseif ($h -eq $payload["$Old-user"]) { 'old' } else { $h.Substring(0, 12) } }
function Show-State($who, [string]$label, [int[]]$was) {
  $exe = Join-Path $who.Folder 'roomlerd.exe'
  $there = @(Get-ChildItem -LiteralPath $who.Folder -Force -ErrorAction SilentlyContinue)
  $left = @($names | Where-Object { $there.Name -notcontains $_ })
  $versions = @('roomlerd.exe', 'roomlerdw.exe', 'roomler.exe' | ForEach-Object { $f = Join-Path $who.Folder $_; "$_ $(if (Test-Path -LiteralPath $f) { (Get-Item -LiteralPath $f).VersionInfo.ProductVersion } else { 'MISSING' })" })
  $says = @(Invoke-There $who "`$d = `"`$env:LOCALAPPDATA\Programs\Roomler`"; if (Test-Path `"`$d\roomler.exe`") { & `"`$d\roomler.exe`" --version } else { 'no roomler.exe' }" 60) -join ' '
  $procs = @(Get-Theirs $who)
  $run = @($procs | ForEach-Object { $f = try { ([Lab.Native]::MappedFile([int]$_.ProcessId)) -replace '^\\Device\\[^\\]+', '' } catch { 'not read' }; "$($_.Name) $($_.ProcessId) runs $(Split-Path -Leaf $f)$(if ($was -contains $_.ProcessId) { ', from before' })" })
  $task = Get-ScheduledTask -TaskName "Roomler-$($who.Sid)" -ErrorAction SilentlyContinue
  $apps = @(Get-ItemProperty "Registry::HKEY_USERS\$($who.Sid)\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*", 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue | Where-Object DisplayName -like 'Roomler*' | ForEach-Object { "$($_.DisplayName) $($_.DisplayVersion)" })
  $products = @(Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\$($who.Sid)\Products" -ErrorAction SilentlyContinue | ForEach-Object { $p = Get-ItemProperty "$($_.PSPath)\InstallProperties" -ErrorAction SilentlyContinue; if ($p.DisplayName -like 'Roomler*') { "$($p.DisplayVersion)" } elseif (-not $p) { 'one without properties' } })
  Write-Host "${label}: roomlerd.exe at the path: the $(Get-Which $exe) one; $($versions -join ', '); missing: $(if ($left) { $left -join ', ' } else { 'none' }); others there: $(@($there.Name | Where-Object { $names -notcontains $_ }) -join ', ')"
  Write-Host "${label}: roomler --version says: $says"
  Write-Host "${label}: processes: $(if ($run) { $run -join '; ' } else { 'none' })"
  Write-Host "${label}: its task: $(if ($task) { "$($task.State), $($task.Actions[0].Execute) $($task.Actions[0].Arguments)" } else { 'gone' }); Apps lists: $(if ($apps) { $apps -join '; ' } else { 'nothing of ours' }); Windows Installer's products of the account: $(if ($products) { $products -join '; ' } else { 'none' })"
  [pscustomobject]@{ File = Get-Which $exe; Missing = $left.Count; Says = $says; Daemon = @($procs | Where-Object Name -eq 'roomlerd.exe').Count; Launcher = @($procs | Where-Object Name -eq 'roomlerdw.exe').Count; Task = [bool]$task; Apps = $apps -join '; ' }
}
function Wait-Daemon($who, [int]$seconds, [int[]]$not = @()) {
  $clock = [Diagnostics.Stopwatch]::StartNew(); $steady = 0
  while ($clock.Elapsed.TotalSeconds -lt $seconds) {
    $two = @(Get-Theirs $who | Where-Object { $not -notcontains $_.ProcessId })
    if (@($two | Where-Object Name -eq 'roomlerd.exe').Count -ge 1 -and @($two | Where-Object Name -eq 'roomlerdw.exe').Count -ge 1) { $steady++; if ($steady -ge 5) { return $two } } else { $steady = 0 }
    Start-Sleep -Seconds 1
  }
  @()
}

$start = "Start-ScheduledTask -TaskName `"Roomler-`$([Security.Principal.WindowsIdentity]::GetCurrent().User.Value)`""
function Invoke-Cell([string]$cell, [string]$label) {
  $who = New-SignedIn
  try {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $who.Cfg) | Out-Null
    $id = '0' * 23
    Invoke-There $who "`$c = `"`$env:APPDATA\roomler\roomler\config`"; New-Item -ItemType Directory -Force `$c | Out-Null; 'server_url = `"http://127.0.0.1:9`"', 'agent_token = `"none`"', 'agent_id = `"${id}1`"', 'tenant_id = `"${id}2`"', 'machine_id = `"smoke`"', 'machine_name = `"smoke`"', 'auto_update = false' | Set-Content -Encoding ascii `"`$c\config.toml`"" | Out-Null
    $said = @(Invoke-There $who "`$p = Start-Process msiexec.exe -ArgumentList '/i `"$oldMsi`" /qn /norestart /l*v `"$share\$label-old.log`"' -PassThru; `$null = `$p.Handle; `$p.WaitForExit(); `"exit `$(`$p.ExitCode)`"" 200)
    Write-Host "${label}: the old version, put in by the account itself: $said"
    $exe = Join-Path $who.Folder 'roomlerd.exe'
    if ((Get-Which $exe) -ne 'old') { throw "the old package did not put its roomlerd.exe there" }
    if (-not (Wait-Daemon $who 20)) { Invoke-There $who $start | Out-Null }
    $two = @(Wait-Daemon $who 90); if (-not $two) { throw 'its task started no daemon' }
    if ($cell -eq 'stopped') {
      Invoke-There $who "& `"`$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe`" service stop" | ForEach-Object { Write-Host "${label}: service stop: $_" }
      Start-Sleep -Seconds 3
    }
    $was = @(Get-Theirs $who | ForEach-Object ProcessId)
    $null = Show-State $who "$label, before" $was

    $msi = if ($cell -like 'fix*') { New-Fixed } else { $newMsi }
    $log = "$share\$label.log"; $asked = "$share\$label.asked.txt"; $flag = "$share\$label.hold.txt"
    Invoke-There $who "Start-Process '$holder' -ArgumentList 'person `"$asked`" `"$flag-person`"'" | Out-Null
    foreach ($i in 1..100) { if (Test-Path -LiteralPath "$flag-person") { break }; Start-Sleep -Milliseconds 100 }
    $hold = if ($cell -like '*moment') { Start-Helper $flag "hold `"$exe`" `"$flag`" `"$log`" `"$share\none`" 80" }
    $t0 = [DateTime]::UtcNow
    $said = @(Invoke-There $who "`$p = Start-Process msiexec.exe -ArgumentList '/i `"$msi`" /l*v! `"$log`"' -PassThru; `$null = `$p.Handle; if (`$p.WaitForExit(240000)) { `"`$(`$p.ExitCode)`" } else { `$p.Kill(); 'none in 240 s' }" 300)
    $exit = ($said -join ' ').Trim(); $secs = [int]([DateTime]::UtcNow - $t0).TotalSeconds
    Stop-Helper $hold; Set-Content -LiteralPath "$flag-person.stop" -Value stop
    if ($hold) { Get-Content -LiteralPath $flag | ForEach-Object { Write-Host "${label}: the other program: $_" } }
    $questions = @(Get-Content -LiteralPath $asked -ErrorAction SilentlyContinue)
    Write-Host "${label}: the upgrade by hand: exit $exit after $secs s"
    $questions | ForEach-Object { Write-Host "${label}: the person saw: $_" }
    $i = 0; Get-Content -LiteralPath $log -ErrorAction SilentlyContinue | ForEach-Object { $i++; if ($_ -match 'unsafe path|Error 1[0-9]{3}|Info 1[79][0-9]{2}|Note: 1: (2329|1321|1306|1310)|Executing op: ActionStart\(Name=(Stop|Unreg|Remove(Files|Exist)|InstallFiles|Regist|Autost|DaemonB)|Error in rollback skipped|requires a system restart|MainEngineThread is returning|ROLLBACK|User cancelled' -and $_ -notmatch 'Error in rollback skipped.*Error in rollback') { "${label}: log ${i}: $($_.Substring(0, [Math]::Min(280, $_.Length)))" } } | Select-Object -First 60 | Write-Host
    $null = Show-State $who "$label, at the end" $was
    # What comes back by itself, and what the next sign-in would start.
    $two = @(Wait-Daemon $who 60)
    $end = Show-State $who "$label, a minute later" $was
    $byTask = 'not tried'
    if (-not $two) {
      $e = @(Invoke-There $who "try { $start; 'started' } catch { `"`$(`$_.Exception.Message)`" }")
      $two = @(Wait-Daemon $who 60); $byTask = "$e, then $($two.Count) processes"
      Write-Host "${label}: no daemon came back by itself. Its task, started as the next sign-in does: $byTask"
      $end = Show-State $who "$label, after its task was started" $was
    }
    $works = $end.Missing -eq 0 -and $end.File -in 'old', 'new' -and $end.Says -like 'roomler *' -and $end.Daemon -ge 1 -and $end.Launcher -ge 1
    $row = [pscustomobject]@{ Cell = $label; Exit = $exit; Questions = $questions.Count; File = $end.File; WorkingProgram = $works; CameBack = $(if ($byTask -eq 'not tried') { 'by itself' } else { "by the task: $byTask" }); Apps = $end.Apps; Void = '' }
    # Is the way out in the docs a way out? Stop it by hand, and start the package again.
    if ($cell -eq 'hand' -and $exit -ne '0') {
      Invoke-There $who "& `"`$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe`" service stop" | ForEach-Object { Write-Host "$label, again: service stop: $_" }
      Start-Sleep -Seconds 3
      $said = @(Invoke-There $who "`$p = Start-Process msiexec.exe -ArgumentList '/i `"$newMsi`" /qb! /l*v! `"$share\$label-again.log`"' -PassThru; `$null = `$p.Handle; if (`$p.WaitForExit(200000)) { `"`$(`$p.ExitCode)`" } else { `$p.Kill(); 'none' }" 260)
      Write-Host "$label, again: with the daemon stopped by hand first, the same package ends $said"
      $null = Wait-Daemon $who 40; $null = Show-State $who "$label, again" @()
    }
    $row
  } finally {
    foreach ($p in Get-Theirs $who) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    Close-Session $who
    Copy-Item -Path "$share\$label*" -Destination $raw -ErrorAction SilentlyContinue
  }
}
foreach ($c in $Cells -split ',') {
  $cell, $times = $c -split ':'
  foreach ($i in 1..[int]$times) {
    $label = "$cell-$i"
    $row = try { Invoke-Cell $cell $label } catch { Write-Host "VOID ${label}: $($_.Exception.Message) at $($_.InvocationInfo.ScriptLineNumber)"; [pscustomobject]@{ Cell = $label; Exit = ''; Questions = ''; File = ''; WorkingProgram = ''; CameBack = ''; Apps = ''; Void = $_.Exception.Message } }
    $results.Add($row)
    if (-not $row.Void) { Write-Host "READING ${label}: exit $($row.Exit), $($row.Questions) questions, at the path the $($row.File) one, a working program is left: $($row.WorkingProgram) ($($row.CameBack)); Apps lists: $($row.Apps)" }
  }
}
$results | Format-Table -AutoSize -Wrap | Out-String -Width 260 | Write-Host
$results | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $raw 'results.json')
Write-Host "END ${Cells}: $($results.Count) cells, $(@($results | Where-Object Void).Count) void"
if (@($results | Where-Object Void)) { exit 1 }
