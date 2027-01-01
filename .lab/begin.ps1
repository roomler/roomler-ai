# begin.ps1 -Priority <n> (#3473, throwaway): a made-up service that never reports in, a task that Windows starts on its event, and eight busy programs.
param([int]$Priority)
$ErrorActionPreference = 'Continue'; $sys = 'C:\Windows\System32'; $name = 'Lab begin'
@"
==== BARS, written before any reading ====
The task has priority $Priority in its XML (7 is what Windows gives one that says nothing: below normal. 4 is normal, 1 is high).
Its command is sc.exe start of a made-up service that never reports in, so each run ends with an event again, and that starts the next run.
Load: eight busy programs at AboveNormal on this runner's processors, on for 15 minutes. Then 4 minutes without.
Of each event 7000 with error 1053 under load: its time, when Task Scheduler took it (107), made the process (129) and said the command began (200).
B1 the priority helps if at least half of the runs due while the load lasts (the event and its minute, and 2 minutes of load left) begin while it lasts.
B2 a run that begins under load within 30 s of when it was due is in time.
V1 fewer than 2 runs due under load, or fewer than 8 busy programs at the load's end: VOID. V2 control without load: a run begins within 15 s of when it was due, else VOID.
"@
function Say($s) { "{0:HH:mm:ss.fff} {1}" -f [DateTime]::UtcNow, $s }
"system: $((Get-CimInstance Win32_OperatingSystem).Caption), $env:NUMBER_OF_PROCESSORS processors"
wevtutil.exe sl Microsoft-Windows-TaskScheduler/Operational /e:true /q:true
New-Service -Name LabSvc -DisplayName 'Lab Display Name' -BinaryPathName "$sys\ping.exe -n 1000 127.0.0.1" -StartupType Manual | Out-Null
$q = "<QueryList><Query Id='0' Path='System'><Select Path='System'>*[System[Provider[@Name='Service Control Manager'] and EventID=7000] and EventData[Data[@Name='param1']='Lab Display Name' and Data[@Name='param2']='%%1053']]</Select></Query></QueryList>"
$xml = @"
<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Author>lab</Author><URI>\$name</URI></RegistrationInfo>
  <Triggers><EventTrigger><Enabled>true</Enabled><Subscription>$([Security.SecurityElement]::Escape($q))</Subscription><Delay>PT1M</Delay></EventTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>Queue</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
    <Priority>$Priority</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>$sys\sc.exe</Command><Arguments>start LabSvc</Arguments></Exec></Actions>
</Task>
"@
[IO.File]::WriteAllText("$PWD\task.xml", $xml, [Text.Encoding]::Unicode); schtasks.exe /Create /F /TN $name /XML task.xml
Get-ScheduledTask -TaskName $name | ForEach-Object { $s = $_.Settings; "as Windows reads it: start on battery $(-not $s.DisallowStartIfOnBatteries), stops on battery $($s.StopIfGoingOnBatteries), instances $($s.MultipleInstances), limit $($s.ExecutionTimeLimit), priority $($s.Priority), delay $($_.Triggers[0].Delay)" }
function Read-Events($from) {
  $sc = Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager'; Id = 7000; StartTime = $from } -EA SilentlyContinue | Where-Object { $_.Message -match 'Lab Display' } | ForEach-Object { [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); What = '7000' } }
  $ts = Get-WinEvent -FilterHashtable @{ LogName = 'Microsoft-Windows-TaskScheduler/Operational'; Id = 107, 129, 200, 201, 101, 203, 322, 325; StartTime = $from } -EA SilentlyContinue | Where-Object { $_.Message -match $name } | ForEach-Object { [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); What = "$($_.Id)" } }
  @($sc) + @($ts) | Where-Object { $_ } | Sort-Object At }
# control: one chain without load
$c0 = Get-Date; Say 'control: the first start, without load'; $null = sc.exe start LabSvc; Say "it ended with $LASTEXITCODE"; Start-Sleep 75
$ev = @(Read-Events $c0); $ev | ForEach-Object { "   {0:HH:mm:ss.fff} {1}" -f $_.At, $_.What }
$e0 = ($ev | Where-Object What -eq '7000' | Select-Object -First 1).At; $r0 = ($ev | Where-Object What -eq '200' | Select-Object -First 1).At
$late0 = if ($e0 -and $r0) { ($r0 - $e0).TotalSeconds - 60 } else { $null }; $v2 = $null -ne $late0 -and $late0 -le 15; "V2 control: began $([Math]::Round([double]$late0, 1)) s after it was due: $v2"
# the load. This program is above it, or it would read nothing
[Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'High'; $sec = 900
$sp = foreach ($i in 1..8) { $p = Start-Process powershell -WindowStyle Hidden -PassThru -ArgumentList '-NoProfile', '-Command', "`$w=[Diagnostics.Stopwatch]::StartNew();while(`$w.Elapsed.TotalSeconds -lt $($sec + 300)){}"; $p.PriorityClass = 'AboveNormal'; $p }
$on = [DateTime]::UtcNow; $l0 = Get-Date; Say 'the load is on'; Start-Sleep 5; Start-Process sc.exe -ArgumentList 'start', 'LabSvc' -WindowStyle Hidden | Out-Null
while (([DateTime]::UtcNow - $on).TotalSeconds -lt $sec) { Start-Sleep 5 }
$left = @($sp | Where-Object { -not $_.HasExited }).Count; $sp | Stop-Process -Force; $off = [DateTime]::UtcNow; Say "the load is off, $left of 8 were busy to its end"; Start-Sleep 240
$ev = @(Read-Events $c0.AddSeconds(1)); "all events from the control on (7000 failed start; 107 taken by Task Scheduler, 129 process made, 200 command began, 201 command ended)"
$ev | ForEach-Object { "   {0:HH:mm:ss.fff} {1} {2}" -f $_.At, $_.What, $(if ($_.At -lt $on) { 'before' } elseif ($_.At -lt $off) { 'under load' } else { 'after' }) }
$due = 0; $began = 0; $intime = 0
foreach ($e in ($ev | Where-Object { $_.What -eq '7000' })) { $at = $e.At.AddSeconds(60); $took = $ev | Where-Object { $_.What -eq '107' -and $_.At -gt $e.At } | Select-Object -First 1; $r = $ev | Where-Object { $_.What -eq '200' -and $_.At -gt $e.At } | Select-Object -First 1
  $u = $at -gt $on -and $at.AddSeconds(120) -lt $off; $b = $u -and $r -and $r.At -lt $off; if ($u) { $due++ }; if ($b) { $began++; if (($r.At - $at).TotalSeconds -le 30) { $intime++ } }
  "event {0:HH:mm:ss}, due {1}: taken {2} s after it was due, began {3} s after it was due, {4}" -f $e.At, $(if ($u) { 'under load' } else { 'else' }), $(if ($took) { [Math]::Round(($took.At - $at).TotalSeconds, 1) } else { '-' }), $(if ($r) { [Math]::Round(($r.At - $at).TotalSeconds, 1) } else { '-' }), $(if ($b) { 'while the load lasted' } elseif ($u) { 'NOT while it lasted' } else { '' }) }
"==== priority ${Priority}: due under load $due, began under load $began, in time $intime. B1 $(if (-not $v2 -or $due -lt 2 -or $left -lt 8) { 'VOID' } elseif (2 * $began -ge $due) { 'HELPS' } else { 'DOES NOT HELP' }) ===="
schtasks.exe /Delete /F /TN $name; sc.exe delete LabSvc | Out-Null
exit 0
