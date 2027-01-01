# deaf.ps1 (#3473, throwaway): somebody stops a service that has a start trigger on its own errors, and it does not answer in time.
@'
==== BARS, written before any reading ====
The service (two equal names, as ours) has the trigger of run 53130957739 on itself: level 2 (errors) and its own name. It runs. It is held still, as on
a computer that is busy, and then stopped by hand. Windows waits for its answer and writes event 7011, whose last string is the service's name too.
Listener: a second service with the same trigger, which shows that the event was heard.
S1 (3 rounds) the service is let go 10 s after the event. 60 s later it is STOPPED and was not started again. Otherwise RED: the trigger undoes a stop.
S2 (2 rounds) the service is ended by force 10 s after the event, as somebody does whose stop hangs. It has no recovery settings here. 60 s later the
   same. Otherwise RED.
S3 (2 rounds) the service is let go BEFORE the event, 100 s after the stop. The same. Otherwise RED.
V  a round of S1 or S2 in which the event 7011 was not written, or the listener did not run for it, is VOID. In S3 no event is expected.
'@
$ErrorActionPreference = 'Continue'; $sys = 'C:\Windows\System32'; $d = 'C:\lab3473'; New-Item -ItemType Directory -Force $d | Out-Null; $exe = "$d\lab.exe"
function Say($s) { '{0:HH:mm:ss.fff} {1}' -f [DateTime]::UtcNow, $s }
"system: $((Get-CimInstance Win32_OperatingSystem).Caption) $([Environment]::OSVersion.Version), $env:NUMBER_OF_PROCESSORS processors"
& "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /unsafe /platform:x64 /r:System.ServiceProcess.dll "/out:$exe" .lab\lab.cs; if (-not (Test-Path $exe)) { 'VOID: no program'; exit 0 }
function Mode($n, $m) { Set-Content -Path "$d\$n.mode" -Value $m -Encoding ASCII }
function Make($n, $shown, $m, $type = 'Manual') { Mode $n $m; New-Service -Name $n -DisplayName $shown -BinaryPathName "$exe service $n" -StartupType $type | Out-Null }
function Hex([string]$s) { -join ([Text.Encoding]::Unicode.GetBytes($s) | ForEach-Object { $_.ToString('x2') }) }
function Lines($n, $from, $what) { @(Get-Content "$d\$n.log" -EA SilentlyContinue | ForEach-Object { $q = $_ -split "`t"; [pscustomobject]@{ At = [DateTime]::Parse($q[0], $null, 'RoundtripKind'); What = $q[1] } } | Where-Object { $_.At -ge $from -and $_.What -like "$what*" }) }
function Events($from) { @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager'; StartTime = $from.ToLocalTime() } -EA SilentlyContinue | Where-Object { $_.ToXml() -match 'Lab' } | Sort-Object TimeCreated | ForEach-Object { $x = ([xml]$_.ToXml()).Event; [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); Id = $_.Id; Guid = $x.System.Provider.Guid; Data = (@($x.EventData.Data | ForEach-Object { $_.'#text' }) -join ' | ') } }) }
function Ask($n) { $o = (sc.exe start $n | Out-String) -replace '\s+', ' '; $o.Substring(0, [Math]::Min(150, $o.Length)) }
function Settle($n) { $w = [Diagnostics.Stopwatch]::StartNew(); while ($w.Elapsed.TotalSeconds -lt 140) { $s = (Get-Service $n).Status; if ($s -eq 'Stopped') { return }; if ($s -eq 'Running') { Stop-Service $n -Force -EA SilentlyContinue }; Start-Sleep -Milliseconds 200 } }
$guid = '{' + (Get-WinEvent -ListProvider 'Service Control Manager').Id + '}'; function Str($s) { "2:$(Hex "$s`0")" }
Make 'LabSelf' 'LabSelf' 'ok' 'Automatic'; Make 'LabHear' 'Listener' 'ok'; & $exe trigger LabSelf $guid '3:02' (Str 'LabSelf'); & $exe trigger LabHear $guid '3:02' (Str 'LabSelf'); sc.exe qtriggerinfo LabSelf
function Id { (Get-CimInstance Win32_Service -Filter "Name='LabSelf'").ProcessId }
function Round($kind, $n) { ''; if ((Get-Service LabSelf).Status -ne 'Running') { $null = Ask 'LabSelf' }; Settle 'LabHear'; Start-Sleep 3; $id = Id; if (-not $id) { "$kind$n VOID: it did not run"; return }
  & $exe still $id; $from = [DateTime]::UtcNow; $q = Start-Process sc.exe -ArgumentList 'stop', 'LabSelf' -WindowStyle Hidden -PassThru; $null = $q.Handle; Say "$kind$n : stopped by hand, process $id"; $ev = $null
  if ($kind -eq 'S3') { Start-Sleep 100 } else { while (-not $ev -and ([DateTime]::UtcNow - $from).TotalSeconds -lt 200) { Start-Sleep 1; $ev = Events $from | Where-Object Id -eq 7011 | Select-Object -First 1 }; Start-Sleep 10 }
  Say "before it is let go: $((Get-CimInstance Win32_Service -Filter "Name='LabSelf'").State), sc stop $(if ($q.HasExited) { "ended with $($q.ExitCode)" } else { 'still waits' })"
  if ($kind -eq 'S2') { & $exe on $id; Stop-Process -Id $id -Force } else { & $exe on $id }; Start-Sleep 60
  $b = @(Lines 'LabSelf' $from 'BORN'); $hear = @(Lines 'LabHear' $from 'RUNNING'); $state = (Get-Service LabSelf).Status
  Events $from | Where-Object { $_.Data -notmatch 'Listener' } | ForEach-Object { '   {0:HH:mm:ss.fff} event {1}: {2}' -f $_.At, $_.Id, $_.Data }; Lines 'LabSelf' $from '' | ForEach-Object { '   {0:HH:mm:ss.fff} LabSelf {1}' -f $_.At, $_.What }; $hear | ForEach-Object { '   {0:HH:mm:ss.fff} the listener {1}' -f $_.At, $_.What }
  "==== $kind$n $(if ($b.Count -or $state -ne 'Stopped') { 'RED' } elseif ($kind -ne 'S3' -and (-not $ev -or -not $hear)) { 'VOID' } else { 'GREEN' }): $state, started again $($b.Count) times, event 7011 $([bool]$ev), heard $([bool]$hear) ====" }
foreach ($n in 1..3) { Round 'S1' $n }; foreach ($n in 1..2) { Round 'S2' $n }; foreach ($n in 1..2) { Round 'S3' $n }
exit 0
