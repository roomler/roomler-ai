# Throwaway (#5494). A per-User install that runs with a full token takes the next version by
# its OWN updater: the published 0.4.266, started by its own task, finds the published 0.4.267
# in a list of releases on this runner, and starts msiexec itself. A small program of ours has
# roomlerd.exe open for a moment as the old one is removed. Does a delete of the NEW
# roomlerd.exe wait for the next start of Windows?
param([string]$Old = '266', [string]$New = '267', [Parameter(Mandatory)][ValidateSet('moment', 'control')][string]$Cell, [int]$Times = 3)
. "$PSScriptRoot\common.ps1"
$machine = $false
Write-Host "BAR pair 0.4.$Old to $(if ($env:BUILD_VERSION -eq $New) { 'the test build of part 1' } else { "0.4.$New" }), per User, by the installed daemon's own updater, cell $Cell, $Times runs. Fixed before any reading:"
Write-Host 'BAR a run counts only where the daemon itself started msiexec, that msiexec has a FULL token (elevated), it ended, and the new file is at the path; else VOID, made again (three voids at most)'
Write-Host 'BAR moment: a run counts only where the old file was refused to its removal (the other program was in the way); else VOID, made again'
Write-Host 'BAR the reading: DELETE WAITS = an entry "<path>\roomlerd.exe -> (delete)" that was not there before the update, with the new file at that path. The published pair says yes with a hold and no without (run 52746791543); a package with the steps has to say no in every run, exit 0'
Write-Host 'BAR not read here: a real restart. A hosted runner does not come back from one.'
Show-Machine
Write-Host "MACHINE EnableLUA=$((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System').EnableLUA), this script runs in session $((Get-Process -Id $PID).SessionId)"
Add-Type -Namespace Lab -Name Token -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
[DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
[DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
[DllImport("advapi32.dll", SetLastError = true)] static extern bool GetTokenInformation(IntPtr token, int what, out int answer, int size, out int got);
public static string Read(int pid) {
  IntPtr p = OpenProcess(0x1000, false, pid); if (p == IntPtr.Zero) return "not read (" + Marshal.GetLastWin32Error() + ")";
  IntPtr t; bool ok = OpenProcessToken(p, 8, out t); int e = Marshal.GetLastWin32Error(); CloseHandle(p); if (!ok) return "not read (" + e + ")";
  int elevated, type, got; bool a = GetTokenInformation(t, 20, out elevated, 4, out got), b = GetTokenInformation(t, 18, out type, 4, out got); CloseHandle(t);
  if (!a || !b) return "not read";
  return (elevated != 0 ? "elevated" : "NOT elevated") + ", type " + (type == 1 ? "default" : type == 2 ? "full" : "limited");
}
'@
$oldMsi = Get-Package $Old 'user'; $newMsi = Get-Package $New 'user'
$folder = "$env:LOCALAPPDATA\Programs\Roomler"; $exe = Join-Path $folder 'roomlerd.exe'
$cfg = Join-Path $env:APPDATA 'roomler\roomler\config\config.toml'
$data = "$env:LOCALAPPDATA\roomler\roomler"; $record = "$data\data\logs\last-install.json"
function Get-Ours { @(Get-CimInstance Win32_Process -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$folder\*" -and $_.Name -like 'roomlerd*' } | Sort-Object CreationDate) }
# An enrolled device with a made-up enrollment that reaches no server.
function Set-Config {
  New-Item -ItemType Directory -Force -Path (Split-Path -Parent $cfg) | Out-Null
  $id = '0' * 23
  'server_url = "http://127.0.0.1:9"', 'agent_token = "none"', "agent_id = `"${id}1`"", "tenant_id = `"${id}2`"", 'machine_id = "smoke"', 'machine_name = "smoke"', 'auto_update = true' | Set-Content -LiteralPath $cfg -Encoding ascii
}
# The launcher and the daemon, once the same two are there for 4 s.
function Wait-Two([string]$label, [datetime]$since, [int]$seconds = 90) {
  $clock = [Diagnostics.Stopwatch]::StartNew(); $steady = 0; $was2 = ''
  do {
    $two = @(Get-Ours | Where-Object { $_.CreationDate.ToUniversalTime() -ge $since })
    $need = @($two | Where-Object Name -eq 'roomlerd.exe').Count -ge 1 -and @($two | Where-Object Name -eq 'roomlerdw.exe').Count -ge 1
    $ids = ($two | ForEach-Object ProcessId | Sort-Object) -join ','
    if ($need -and $ids -eq $was2) { $steady += 1 } else { $steady = 0; $was2 = $ids }
    if ($steady -ge 4) { break }
    Start-Sleep -Seconds 1
  } while ($clock.Elapsed.TotalSeconds -lt $seconds)
  Write-Host ("{0}: {1} processes of ours after {2:n1} s" -f $label, $two.Count, $clock.Elapsed.TotalSeconds)
  $two
}
$lnk = "$([Environment]::GetFolderPath('Programs'))\Roomler\Roomler.lnk"
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value

# The list of releases, with the published file as it is, its own signature on it.
$feedDir = Join-Path $work 'feed'; New-Item -ItemType Directory -Path $feedDir -Force | Out-Null
$port = 18194; $feed = "http://127.0.0.1:$port"; $asset = Split-Path -Leaf $newMsi
Copy-Item -LiteralPath $newMsi -Destination $feedDir
ConvertTo-Json -Depth 5 -InputObject @(@{
  tag_name = "agent-v0.4.$New"; draft = $false; prerelease = $false
  assets = @(@{ name = $asset; browser_download_url = "$feed/$asset"; size = (Get-Item -LiteralPath $newMsi).Length; digest = 'sha256:' + (Get-FileHash -LiteralPath $newMsi).Hash.ToLowerInvariant() })
}) | Set-Content -LiteralPath (Join-Path $feedDir 'releases') -Encoding utf8NoBOM
@'
import functools, http.server, sys
class H(http.server.SimpleHTTPRequestHandler):
    def guess_type(self, path):
        return 'application/octet-stream' if path.endswith('.msi') else 'application/json'
http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), functools.partial(H, directory=sys.argv[2])).serve_forever()
'@ | Set-Content -LiteralPath (Join-Path $work 'feed.py') -Encoding ascii
$server = Start-Process python -ArgumentList "`"$(Join-Path $work 'feed.py')`"", "$port", "`"$feedDir`"" -PassThru -WindowStyle Hidden -RedirectStandardError (Join-Path $raw 'feed.txt')
foreach ($i in 1..40) { try { $null = Invoke-WebRequest "$feed/releases" -TimeoutSec 5; break } catch { if ($i -eq 40) { throw 'the list of releases does not answer' }; Start-Sleep -Milliseconds 500 } }
[Environment]::SetEnvironmentVariable('ROOMLERD_UPDATE_URL', "$feed/releases", 'Machine')

function Clear-Device([string]$label) {
  Get-Process roomlerd, roomlerdw, roomler-desktop, roomlerd-watch* -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Get-ItemProperty 'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue | Where-Object DisplayName -like 'Roomler*' | ForEach-Object { $null = Invoke-Quiet "$label-x" "/x $($_.PSChildName)" }
  Get-Process roomlerd, roomlerdw, roomler-desktop -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 500
  Restore-Lists
  Remove-Item -LiteralPath $folder, $data, (Split-Path -Parent $cfg) -Recurse -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $exe) { throw "${label}: $exe is still there" }
}
function Get-Which([string]$path) { if (-not (Test-Path -LiteralPath $path)) { return 'no file' }; $h = (Get-FileHash -LiteralPath $path).Hash; if ($h -eq $payload["$New-user"]) { 'new' } elseif ($h -eq $payload["$Old-user"]) { 'old' } else { $h.Substring(0, 12) } }
function Get-Record { try { Get-Content -LiteralPath $record -Raw -ErrorAction Stop | ConvertFrom-Json } catch { $null } }

# With which rights does the daemon run that the package's own task starts? Read once, with
# the update check off.
$script:way = ''
function Read-TaskRights {
  Start-ScheduledTask -TaskName "Roomler-$sid"
  $d = @(Wait-Two 'the task, read once' ([DateTime]::UtcNow.AddSeconds(-1)) 60 | Where-Object Name -eq 'roomlerd.exe')[0]
  if (-not $d) { throw 'the task started no daemon' }
  $token = [Lab.Token]::Read($d.ProcessId)
  $script:way = if ($token -like 'elevated*') { 'task' } else { 'launcher' }
  Write-Host "RIGHTS the daemon that its own task starts here: $token. This script: $([Lab.Token]::Read($PID))"
  if ($script:way -eq 'launcher') { Write-Host "RIGHTS so on this machine, with Windows' prompt on, the daemon has no full token. The cells start the same line of the task from this script, which has one: what the task gives where the prompt is off (EnableLUA=0) or the account is the built-in Administrator" }
  Stop-ScheduledTask -TaskName "Roomler-$sid"
  Get-Process roomlerd, roomlerdw -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 1
}
function Invoke-Cell([string]$label) {
  # Installed with no config and no update check, so the check comes when this script is ready.
  [Environment]::SetEnvironmentVariable('ROOMLERD_AUTO_UPDATE', '0', 'Machine')
  Clear-Device $label
  $null = Invoke-Quiet "$label-old" "/i `"$oldMsi`""
  if ((Get-Which $exe) -ne 'old') { throw "${label}: the old package did not put its roomlerd.exe there" }
  Get-Process roomlerd, roomlerdw -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Set-Config
  if (-not $script:way) { Read-TaskRights }
  [Environment]::SetEnvironmentVariable('ROOMLERD_AUTO_UPDATE', $null, 'Machine')
  Remove-Item Env:ROOMLERD_AUTO_UPDATE -ErrorAction SilentlyContinue; $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  Remove-Item -LiteralPath $data -Recurse -Force -ErrorAction SilentlyContinue
  $before = [System.Collections.Generic.List[string]]@(Get-AllPending)
  $flag = Join-Path $raw "$label.hold.txt"
  $holder = if ($Cell -eq 'moment') { Start-Helper $flag "hold `"$exe`" `"$flag`" `"gone:$lnk`" `"$raw\none`" moment" }
  $task = Get-ScheduledTask -TaskName "Roomler-$sid"
  Write-Host "${label}: its task runs as the account does, $($task.Principal.LogonType), $($task.Principal.RunLevel)"
  $action = $task.Actions[0]
  Write-Host "${label}: started by $($script:way): $(Split-Path -Leaf $action.Execute) $($action.Arguments)"
  $t0 = [DateTime]::UtcNow
  if ($script:way -eq 'task') { Start-ScheduledTask -TaskName "Roomler-$sid" } else { Start-Process -FilePath $action.Execute.Trim('"') -ArgumentList $action.Arguments }
  $daemon = $null; $msi = $null; $clock = [Diagnostics.Stopwatch]::StartNew(); $r = $null
  while ($clock.Elapsed.TotalSeconds -lt 240) {
    if (-not $daemon) {
      $d = Get-CimInstance Win32_Process -Filter "Name='roomlerd.exe'" | Where-Object { $_.CommandLine -match ' run( |$)' } | Select-Object -First 1
      if ($d) { $daemon = $d.ProcessId; Write-Host "${label}: the old daemon (pid $daemon) is up after $([int]$clock.Elapsed.TotalSeconds) s, its token: $([Lab.Token]::Read($daemon))" }
    }
    if (-not $msi) {
      $m = Get-CimInstance Win32_Process -Filter "Name='msiexec.exe'" | Where-Object { $_.CommandLine -like "*/i*$asset*" } | Select-Object -First 1
      if ($m) {
        $by = Get-CimInstance Win32_Process -Filter "ProcessId=$($m.ParentProcessId)"
        $msi = [pscustomobject]@{ Pid = $m.ProcessId; By = $m.ParentProcessId; Token = [Lab.Token]::Read($m.ProcessId) }
        Write-Host "${label}: msiexec (pid $($msi.Pid)) after $([int]$clock.Elapsed.TotalSeconds) s, started by $($by.Name) $($msi.By), its token: $($msi.Token); its line: $($m.CommandLine -replace [regex]::Escape($env:LOCALAPPDATA), '%LOCALAPPDATA%' -replace [regex]::Escape($env:TEMP), '%TEMP%')"
      }
    } else {
      $r = Get-Record
      if ($r -and $r.status -ne 'InProgress' -and -not (Get-Process -Name 'roomlerd-watch*' -ErrorAction SilentlyContinue)) { break }
    }
    if (-not $msi -and $clock.Elapsed.TotalSeconds -gt 100) { break }
    Start-Sleep -Milliseconds 100
  }
  Stop-Helper $holder
  if ($holder) { Get-Content -LiteralPath $flag | ForEach-Object { Write-Host "${label}: the other program: $_" } }
  $came = @(foreach ($op in Get-AllPending) { if (-not $before.Remove($op)) { $op } })
  $file = Get-Which $exe
  $log = $null
  if ($r.installer_path) { $log = Join-Path $raw "$label.log"; Copy-Item -LiteralPath "$($r.installer_path).log" -Destination $log -ErrorAction SilentlyContinue; Copy-Item -LiteralPath $record -Destination (Join-Path $raw "$label.last-install.json") }
  $lines = @(if ($log) { Get-Content -LiteralPath $log -ErrorAction SilentlyContinue })
  $removal = Get-Removal $lines
  $i = 0; $lines | ForEach-Object { $i++; if ($_ -match 'Info 190\d|Note: 1: 2329|held in use|unsafe path|Error 1[0-9]{3}|requires a system restart|MainEngineThread is returning|MSI_LUA|running elevated|Privileged') { Write-Host "${label}: log ${i}: $($_.Substring(0, [Math]::Min(260, $_.Length)))" } }
  $our = @(Get-OurLines $lines); $our | ForEach-Object { Write-Host "${label}: our steps: $_" }
  $came | ForEach-Object { Write-Host "${label}: new, waits for the next start: $_" }
  # Is a daemon of the new version up again?
  Start-Sleep -Seconds 3
  $up = @(Wait-Two "$label, after" $t0.AddSeconds(1) 90 | Where-Object { $_.ProcessId -ne $daemon })
  Write-Host "${label}: the updater's record: exit $($r.installer_exit_code), $($r.status), note: $($r.note)"
  if (-not $msi) { Get-ChildItem "$data\data\logs" -File -ErrorAction SilentlyContinue | ForEach-Object { Get-Content -LiteralPath $_.FullName -Tail 25 } | ForEach-Object { Write-Host "${label}: the daemon's log: $_" } }
  $why = @(
    if (-not $msi) { 'the daemon started no msiexec' } elseif ($msi.Token -notlike 'elevated*') { "msiexec's token: $($msi.Token)" }
    if (-not $r -or $r.status -eq 'InProgress') { 'the update did not end' }
    if ($file -ne 'new') { "at the path: the $file one" }
    if ($Cell -eq 'moment' -and $removal -notin 'left to the next start', 'refused, then removed') { "the other program was not in the way (the old file: $removal)" }
  )
  $row = [pscustomobject]@{
    Run = $label; Exit = $r.installer_exit_code; Token = $msi.Token; OldFile = $removal; AtPath = $file
    DeleteWaits = [bool]@($came | Where-Object { $_ -like "*$exe -> (delete)" }).Count; New = $came.Count; Dropped = [bool]@($our -match '^spare: dropped the delete of .*roomlerd\.exe').Count; Record = "$($r.status)"
    Runs = @($up | ForEach-Object { "$($_.Name)=$((Get-Item -LiteralPath $_.ExecutablePath).VersionInfo.ProductVersion)" }) -join ' '; Void = $why -join '; '
  }
  Write-Host "READING ${label}, $($called[$Old]) to $($called[$New]): $(if ($row.Void) { "VOID: $($row.Void)" } else { "a delete of the NEW roomlerd.exe waits for the next start: $(if ($row.DeleteWaits) { 'YES' } else { 'no' }); msiexec exited $($row.Exit); the old file: $removal; running now: $($row.Runs)" })"
  $row
}
$voids = 0; $n = 0
while (@($results | Where-Object { -not $_.Void }).Count -lt $Times) {
  $n++
  $row = Invoke-Cell "$Cell-$n"
  $results.Add($row)
  if ($row.Void) { $voids++; if ($voids -gt 3) { break } }
}
Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
$results | Format-Table -AutoSize -Wrap | Out-String -Width 260 | Write-Host
$results | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $raw 'results.json')
$good = @($results | Where-Object { -not $_.Void })
Write-Host "END ${Cell}, $($called[$Old]) to $($called[$New]): $($good.Count) counted, $voids void; a delete of the new roomlerd.exe waits in $(@($good | Where-Object DeleteWaits).Count) of $($good.Count); exit 0 in $(@($good | Where-Object Exit -eq 0).Count); our step took the delete out in $(@($good | Where-Object Dropped).Count)"
if ($good.Count -lt $Times) { exit 1 }
