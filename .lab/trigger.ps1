# trigger.ps1 (#3473, throwaway, second run): a custom start trigger on the Service Control Manager's own events. Made-up services, no product in this job.
@'
==== BARS, written before any reading of this run ====
Known from run 53128782502 (windows-2025): a trigger with the service's name as its one string started the listener 0.05 to 0.08 s after a failed start
with error 1053, 3 of 3. Windows gave the reason 5 and the argument "TriggerStarted", not the reason 4 that the bar of that run asked for, so by its
own bar that run was red. Here a start counts as the trigger's if Windows passes "TriggerStarted". Several strings work as OR, not as AND.
In this run the victim's two names are the same word, as with our service.
Listeners are services that report in at once and have a trigger; each has another filter. CANDIDATE: level 2 (errors) and the victim's name.
A  the candidate ran within 15 s of the event in 3 of 3 failed starts with error 1053. Otherwise the trigger is no way.
B  the candidate did NOT run within 20 s after: the 1053 of a service whose name begins with the victim's, and of one whose name ends with it;
   the victim's program missing; a file that is no program; stopped by hand; ended by force; its start type changed while it is stopped;
   switched off and on again. Each needs its control, another listener that ran for that event, otherwise VOID.
O  another service, asked for while one with the candidate on ITSELF tries without a pause: 10 s or more in one of up to five, and the trigger is OUT.
   All five under 5 s: no harm. Between: read again. VOID if it needs 5 s or more alone. (The start of a computer is not read by this.)
   Shown beside it: the same during ONE failed start without a trigger.
C  shown: the pause between the tries; whether it runs once it can; whether it stays stopped for 90 s after a stop by hand; whether switching it
   off ends the tries.
L  shown: the same service, able to run, started under eight busy programs at AboveNormal for 5 minutes: its tries, and when it ran after the load.
E  the start type is automatic after the trigger was set, and the trigger is still there after the configuration, the description and the
   recovery settings were written again. Otherwise RED.
Windows on this runner waits 120 s for a service to report in, 30 s on a usual computer. So each try is four times as long here.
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
$name = 'LabVictim'; Make 'LabVictim' $name 'never'; Make 'LabVictimTwo' 'LabVictimTwo' 'never'; Make 'TwoLabVictim' 'TwoLabVictim' 'never'
$guid = '{' + (Get-WinEvent -ListProvider 'Service Control Manager').Id + '}'; "provider, from this computer: $guid"
function Str($s) { "2:$(Hex "$s`0")" }
$filters = [ordered]@{ LabCand = @('3:02', (Str $name)); LabNameStr = @(Str $name); LabCodeStr = @(Str '%%1053'); LabFirstStr = @(Str '120000'); LabMidStr = @(Str 'demand start'); LabIs2 = @(Str '%%2'); LabIs193 = @(Str '%%193'); LabStopped = @(Str 'stopped'); LabOnce = @(Str '1'); LabOfAfter = @('3:02', (Str 'LabVictimTwo')); LabOfBefore = @('3:02', (Str 'TwoLabVictim')) }
foreach ($k in $filters.Keys) { Make $k "Listener $k" 'ok'; & $exe trigger $k $guid @($filters[$k]) }
sc.exe qtriggerinfo LabCand
$script:table = @(); function Kind($kind, $do, $wait = 20) { $from = [DateTime]::UtcNow; $said = & $do; Start-Sleep $wait; $ev = Events $from; ''; Say "KIND $kind : $said"; $ev | Where-Object { $_.Data -notmatch 'Listener' } | ForEach-Object { '   {0:HH:mm:ss.fff} event {1}: {2}' -f $_.At, $_.Id, $_.Data }
  $at = ($ev | Where-Object { $_.Id -ne 7036 -and $_.Data -notmatch 'Listener' } | Select-Object -First 1).At
  foreach ($k in $filters.Keys) { $r = Lines $k $from 'RUNNING' | Select-Object -First 1; if ($r) { '   {0} ran {1:HH:mm:ss.fff}{2}, {3}' -f $k, $r.At, $(if ($at) { ', {0:n2} s after the event' -f ($r.At - $at).TotalSeconds }), $r.What }; $script:table += [pscustomobject]@{ Kind = $kind; Filter = $k; Ran = [bool]$r; Good = [bool]($r -and $at -and $r.What -match 'TriggerStarted' -and ($r.At - $at).TotalSeconds -le 15) } }
  foreach ($k in $filters.Keys) { if ((Get-Service $k).Status -ne 'Stopped') { Settle $k } } }
foreach ($n in 1..3) { Kind "1053-$n" { Ask 'LabVictim' } }
Kind 'after' { Ask 'LabVictimTwo' }; Kind 'before' { Ask 'TwoLabVictim' }
sc.exe config LabVictim binPath= "$sys\no-such-program.exe" | Out-Null; Kind 'missing' { Ask 'LabVictim' }
sc.exe config LabVictim binPath= "$sys\drivers\etc\hosts" | Out-Null; Kind 'noprogram' { Ask 'LabVictim' }
sc.exe config LabVictim binPath= "$exe service LabVictim" | Out-Null; Mode 'LabVictim' 'ok'; Kind 'byhand' { Ask 'LabVictim'; Start-Sleep 3; (sc.exe stop LabVictim | Out-String) -replace '\s+', ' ' }
Kind 'force' { Ask 'LabVictim'; Start-Sleep 3; $id = (Get-CimInstance Win32_Service -Filter "Name='LabVictim'").ProcessId; Stop-Process -Id $id -Force; "ended $id" }
Kind 'type' { (sc.exe config LabVictim start= auto | Out-String).Trim() }; $type = (Get-Service LabVictim).Status
Kind 'offon' { sc.exe config LabVictim start= disabled | Out-Null; Start-Sleep 2; (sc.exe config LabVictim start= demand | Out-String).Trim() }
function Ran($kind, $f) { ($table | Where-Object { $_.Kind -eq $kind -and $_.Filter -eq $f }).Ran }
$ctl = [ordered]@{ after = 'LabOfAfter'; before = 'LabOfBefore'; missing = 'LabIs2'; noprogram = 'LabIs193'; byhand = 'LabStopped'; force = 'LabOnce'; type = 'LabNameStr'; offon = 'LabNameStr' }; ''; '==== A and B ===='
foreach ($k in $filters.Keys) { "$k : in time in $(@($table | Where-Object { $_.Kind -like '1053-*' -and $_.Filter -eq $k -and $_.Good }).Count) of 3; ran for others: $(@($ctl.Keys | Where-Object { Ran $_ $k }) -join ', ')" }
$a3 = @($table | Where-Object { $_.Kind -like '1053-*' -and $_.Filter -eq 'LabCand' -and $_.Good }).Count; "A $(if ($a3 -eq 3) { 'GREEN' } else { 'RED' }): $a3 of 3"
foreach ($k in $ctl.Keys) { "B $k : $(if (Ran $k 'LabCand') { 'RED' } elseif (Ran $k $ctl[$k]) { 'GREEN' } else { "VOID, its control $($ctl[$k]) did not run" })" }
foreach ($k in $filters.Keys) { sc.exe triggerinfo $k delete | Out-Null }; if (-not $a3) { '==== the candidate does not fire: the trigger is no way ===='; exit 0 }
Make 'LabSelf' 'LabSelf' 'never' 'Automatic'; Make 'LabSlow' 'LabSlow' 'never'; Make 'LabOther' 'LabOther' 'ok'; & $exe trigger LabSelf $guid '3:02' (Str 'LabSelf'); 'E, after the trigger was set:'; (sc.exe qc LabSelf | Select-String START_TYPE).Line; $q1 = (sc.exe qtriggerinfo LabSelf | Out-String).Trim(); $q1
function Other($when) { $w = [Diagnostics.Stopwatch]::StartNew(); $p = Start-Process sc.exe -ArgumentList 'start', 'LabOther' -WindowStyle Hidden -PassThru; while (-not (Lines 'LabOther' ([DateTime]::UtcNow.AddSeconds(-$w.Elapsed.TotalSeconds - 1)) 'RUNNING') -and $w.Elapsed.TotalSeconds -lt 300) { Start-Sleep -Milliseconds 50 }; $script:took = [Math]::Round($w.Elapsed.TotalSeconds, 1); Say "another service, $when : running after $took s"; Settle 'LabOther'; Start-Sleep 2 }
function Self($from) { @(Lines 'LabSelf' $from 'BORN') }
''; '==== O and C ===='; Other 'alone'; $al = $took; Other 'alone'; $al = [Math]::Max($al, $took)
Start-Process sc.exe -ArgumentList 'start', 'LabSlow' -WindowStyle Hidden; Start-Sleep 10; Other 'during one failed start without a trigger'; Settle 'LabSlow'
$from = [DateTime]::UtcNow; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden; Start-Sleep 130; $tk = @(); foreach ($n in 1..5) { $st = (Get-CimInstance Win32_Service -Filter "Name='LabSelf'").State; Other "while the first one tries ($st)"; $tk += $took; if (@($tk | Where-Object { $_ -ge 10 }).Count -ge 2) { break }; Start-Sleep 12 }
while (([DateTime]::UtcNow - $from).TotalSeconds -lt 400) { Start-Sleep 1 }; $born = Self $from; "tries in $([Math]::Round(([DateTime]::UtcNow - $from).TotalSeconds)) s: $($born.Count)"
Events $from | Where-Object { $_.Id -eq 7000 } | ForEach-Object { $x = $_; $nx = $born | Where-Object At -gt $x.At | Select-Object -First 1; '   event {0:HH:mm:ss.fff}, the next try {1} s later' -f $x.At, $(if ($nx) { ($nx.At - $x.At).TotalSeconds } else { '-' }) }
$top = ($tk | Measure-Object -Maximum).Maximum; "O $(if ($al -ge 5 -or $born.Count -lt 2) { 'VOID' } elseif ($top -ge 10) { 'OUT' } elseif ($top -lt 5) { 'NO HARM' } else { 'READ AGAIN' }): alone at most $al s, while it tries $($tk -join ', ') s, tries $($born.Count)"
$t0 = [DateTime]::UtcNow; Mode 'LabSelf' 'ok'; Say 'it is able to run from now on'; Start-Sleep 140; Lines 'LabSelf' $t0 '' | ForEach-Object { '   {0:HH:mm:ss.fff} {1}' -f $_.At, $_.What }; "state: $((Get-Service LabSelf).Status)"
$t0 = [DateTime]::UtcNow; $null = sc.exe stop LabSelf; Start-Sleep 90; "90 s after a stop by hand: $((Get-Service LabSelf).Status), starts since $((Self $t0).Count)"
Mode 'LabSelf' 'never'; $t0 = [DateTime]::UtcNow; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden; Start-Sleep 20; $b4 = (Self $t0).Count; $x = (sc.exe config LabSelf start= disabled | Out-String).Trim(); $t1 = [DateTime]::UtcNow; Start-Sleep 150; "switched off while it tried ($b4 tries before; $x): $((Get-Service LabSelf).Status), starts in 150 s since $((Self $t1).Count)"
''; '==== E ===='; sc.exe config LabSelf start= auto binPath= "$exe service LabSelf" DisplayName= LabSelf | Out-Null; sc.exe description LabSelf 'written again' | Out-Null; sc.exe failure LabSelf reset= 86400 actions= restart/5000/restart/30000/restart/60000 | Out-Null; sc.exe failureflag LabSelf 1 | Out-Null
$st = (sc.exe qc LabSelf | Select-String START_TYPE).Line.Trim(); $q2 = (sc.exe qtriggerinfo LabSelf | Out-String).Trim(); "E $(if ($st -match 'AUTO_START' -and $q1 -eq $q2) { 'GREEN' } else { "RED`n$q2" }): $st"
''; '==== L ===='; [Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'High'; Mode 'LabSelf' 'ok'; Start-Sleep 5; $null = sc.exe stop LabSelf; Settle 'LabSelf'; $from = [DateTime]::UtcNow
$sp = foreach ($i in 1..8) { $p = Start-Process powershell -WindowStyle Hidden -PassThru -ArgumentList '-NoProfile', '-Command', "`$w=[Diagnostics.Stopwatch]::StartNew();while(`$w.Elapsed.TotalSeconds -lt 700){}"; $p.PriorityClass = 'AboveNormal'; $p }; Start-Sleep 4; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden
while (([DateTime]::UtcNow - $from).TotalSeconds -lt 300) { Start-Sleep 2 }; $left = @($sp | Where-Object { -not $_.HasExited }).Count; $sp | Stop-Process -Force; $off = [DateTime]::UtcNow; Say "the load is off, $left of 8 were busy to its end"; Start-Sleep 150
Events $from | Where-Object { $_.Id -in 7000, 7009 } | ForEach-Object { '   {0:HH:mm:ss.fff} event {1}: {2}' -f $_.At, $_.Id, $_.Data }; Lines 'LabSelf' $from '' | ForEach-Object { '   {0:HH:mm:ss.fff} {1}{2}' -f $_.At, $_.What, $(if ($_.At -gt $off) { ', {0:n1} s after the load' -f ($_.At - $off).TotalSeconds }) }; "state at the end: $((Get-Service LabSelf).Status)"
exit 0
