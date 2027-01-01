# trigger.ps1 (#3473, throwaway): a custom start trigger on the Service Control Manager's own event 7000. Made-up services, no product in this job.
@'
==== BARS, written before any reading ====
Listeners are services that report in at once and have a custom start trigger on the provider of event 7000. They write down when they ran and
the reason that Windows gives them (4 is a trigger, 1 is somebody's order). Each has another filter. A victim's start is made to fail.
A  a filter FIRES if its listener ran, for reason 4, within 15 s of the event in 3 of 3 failed starts of the victim with error 1053.
B  a filter that fires is CLEAN if its listener did not run within 20 s after: the victim's program missing (%%2); a file that is no program
   (%%193); the 1053 of a service whose name begins with the victim's name, and of one whose name ends with it; the victim started and then
   stopped by hand; the victim switched off and asked for. Each needs its control, a listener that did run for that event, otherwise VOID.
   (Switched off: no event is expected, so no control, shown as such. By hand: control is the listener with the name alone, shown.)
C  shown: a service with a clean filter on ITSELF, start type automatic, that never reports in: its starts in 5 minutes and the pause between;
   how long ANOTHER service needs to start meanwhile, beside the same without it; whether it runs as soon as it can;
   whether it stays stopped for 90 s after a stop by hand; whether switching it off ends the tries.
L  shown: the same service, able to run, started under eight busy programs at AboveNormal for 5 minutes: its tries, and when it ran after the load.
E  the start type is automatic after the trigger was set, and the trigger is still there after the configuration, the description and the
   recovery settings were written again. Otherwise RED.
If no filter with the name and the error fires, the trigger is no way, and the rest is not read.
'@
$ErrorActionPreference = 'Continue'; $sys = 'C:\Windows\System32'; $d = 'C:\lab3473'; New-Item -ItemType Directory -Force $d | Out-Null; $exe = "$d\lab.exe"
function Say($s) { '{0:HH:mm:ss.fff} {1}' -f [DateTime]::UtcNow, $s }
"system: $((Get-CimInstance Win32_OperatingSystem).Caption) $([Environment]::OSVersion.Version), $env:NUMBER_OF_PROCESSORS processors"
& "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /unsafe /platform:x64 /r:System.ServiceProcess.dll "/out:$exe" .lab\lab.cs; if (-not (Test-Path $exe)) { 'VOID: no program'; exit 0 }
function Mode($n, $m) { Set-Content -Path "$d\$n.mode" -Value $m -Encoding ASCII }
function Make($n, $shown, $m, $type = 'Manual') { Mode $n $m; New-Service -Name $n -DisplayName $shown -BinaryPathName "$exe service $n" -StartupType $type | Out-Null }
function Hex([string]$s) { -join ([Text.Encoding]::Unicode.GetBytes($s) | ForEach-Object { $_.ToString('x2') }) }
function Lines($n, $from, $what) { @(Get-Content "$d\$n.log" -EA SilentlyContinue | ForEach-Object { $q = $_ -split "`t"; [pscustomobject]@{ At = [DateTime]::Parse($q[0], $null, 'RoundtripKind'); What = $q[1] } } | Where-Object { $_.At -ge $from -and $_.What -like "$what*" }) }
function Events($from) { @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager'; StartTime = $from.ToLocalTime() } -EA SilentlyContinue | Where-Object { $_.ToXml() -match 'Lab ' } | Sort-Object TimeCreated | ForEach-Object { $x = ([xml]$_.ToXml()).Event; [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); Id = $_.Id; Guid = $x.System.Provider.Guid; Data = (@($x.EventData.Data | ForEach-Object { $_.'#text' }) -join ' | ') } }) }
function Ask($n) { $o = (sc.exe start $n | Out-String) -replace '\s+', ' '; $o.Substring(0, [Math]::Min(150, $o.Length)) }
function Settle($n) { $w = [Diagnostics.Stopwatch]::StartNew(); while ($w.Elapsed.TotalSeconds -lt 40) { $s = (Get-Service $n).Status; if ($s -eq 'Stopped') { return }; if ($s -eq 'Running') { Stop-Service $n -Force -EA SilentlyContinue }; Start-Sleep -Milliseconds 200 } }
$name = 'Lab Display Name'; Make 'LabVictim' $name 'never'; Make 'LabAfter' "$name Two" 'never'; Make 'LabBefore' "Two $name" 'never'
# the provider and the payload, from this computer
$from = [DateTime]::UtcNow; $null = Ask 'LabVictim'; Start-Sleep 2; $e = Events $from | Where-Object Id -eq 7000 | Select-Object -First 1; $guid = $e.Guid; "provider of event 7000: $guid, data: $($e.Data)"; if (-not $guid) { 'VOID: no event 7000'; exit 0 }
logman.exe create trace lab3473 -p $guid 0xffffffffffffffff 0xff -o "$d\t.etl" -ets | Select-Object -Last 1; $null = Ask 'LabVictim'; Start-Sleep 2; logman.exe stop lab3473 -ets | Select-Object -Last 1
$b = [IO.File]::ReadAllBytes((Get-ChildItem "$d\t*.etl" | Select-Object -First 1).FullName); $lat = [Text.Encoding]::GetEncoding(28591); $t = $lat.GetString($b); $find = $lat.GetString([Text.Encoding]::Unicode.GetBytes($name)); $full = $null; $i = -1
while (($i = $t.IndexOf($find, $i + 1, [StringComparison]::Ordinal)) -ge 0) { if ($i -ge 80 -and [BitConverter]::ToUInt16($b, $i - 40) -eq 7000) { $len = [BitConverter]::ToUInt16($b, $i - 80) - 80; $pg = New-Object Guid (, [byte[]]$b[($i - 56)..($i - 41)]); $full = -join ($b[$i..($i + $len - 1)] | ForEach-Object { $_.ToString('x2') }); "the event as it is written: provider $pg, level $($b[$i - 36]), keyword 0x$([BitConverter]::ToUInt64($b, $i - 32).ToString('x')), $len bytes: $full"; break } }
if (-not $full) { 'the raw event was not found in the trace: the filter with the whole payload is left out' }
$n0 = Hex "$name`0"; $c0 = Hex "%%1053`0"
$filters = [ordered]@{ LabAny = @(); LabTwoStr = @("2:$n0", "2:$c0"); LabOneStr = @("2:$n0$c0"); LabMulti = @("2:$n0${c0}0000"); LabBin = @("1:$n0$c0"); LabTwoBin = @("1:$n0", "1:$c0"); LabNameStr = @("2:$n0"); LabNameBin = @("1:$n0"); LabCodeStr = @("2:$c0") }
if ($full) { $filters.LabFull = @("1:$full") }
foreach ($p in 'After', 'Before') { $o = if ($p -eq 'After') { "$name Two" } else { "Two $name" }; $filters["LabOf$p"] = @("2:$(Hex "$o`0")", "2:$c0"); $filters["LabOfBin$p"] = @("1:$(Hex "$o`0")$c0") }
foreach ($k in $filters.Keys) { Make $k "Listener $k" 'ok'; & $exe trigger $k $guid @($filters[$k]) }
sc.exe qtriggerinfo LabTwoStr
$script:table = @(); function Kind($kind, $do, $wait) { $from = [DateTime]::UtcNow; $said = & $do; Start-Sleep $wait; $ev = Events $from; ''; Say "KIND $kind : $said"; $ev | Where-Object { $_.Data -notmatch 'Listener' } | ForEach-Object { '   {0:HH:mm:ss.fff} event {1}: {2}' -f $_.At, $_.Id, $_.Data }
  $at = ($ev | Where-Object Id -eq 7000 | Select-Object -First 1).At
  foreach ($k in $filters.Keys) { $r = Lines $k $from 'RUNNING' | Select-Object -First 1; if ($r) { '   {0} ran {1:HH:mm:ss.fff}{2}, {3}' -f $k, $r.At, $(if ($at) { ', {0:n2} s after the event' -f ($r.At - $at).TotalSeconds }), $r.What }; $script:table += [pscustomobject]@{ Kind = $kind; Filter = $k; Ran = [bool]$r; Good = [bool]($r -and $at -and $r.What -like 'RUNNING reason 4*' -and ($r.At - $at).TotalSeconds -le 15) } }
  foreach ($k in $filters.Keys) { if ($k -ne 'LabAny' -and (Get-Service $k).Status -ne 'Stopped') { Settle $k } } }
foreach ($n in 1..3) { Kind "1053-$n" { Ask 'LabVictim' } 20; if ($n -eq 1) { sc.exe triggerinfo LabAny delete | Out-Null; Settle 'LabAny' } }
Kind 'after' { Ask 'LabAfter' } 20; Kind 'before' { Ask 'LabBefore' } 20
sc.exe config LabVictim binPath= "$sys\no-such-program.exe" | Out-Null; Kind 'missing' { Ask 'LabVictim' } 20
sc.exe config LabVictim binPath= "$sys\drivers\etc\hosts" | Out-Null; Kind 'noprogram' { Ask 'LabVictim' } 20
sc.exe config LabVictim binPath= "$exe service LabVictim" | Out-Null; Mode 'LabVictim' 'ok'; Kind 'byhand' { Ask 'LabVictim'; Start-Sleep 3; (sc.exe stop LabVictim | Out-String) -replace '\s+', ' ' } 20
sc.exe config LabVictim start= disabled | Out-Null; Kind 'off' { Ask 'LabVictim' } 20
function Ran($kind, $f) { ($table | Where-Object { $_.Kind -eq $kind -and $_.Filter -eq $f }).Ran }
$others = 'after', 'before', 'missing', 'noprogram', 'byhand', 'off'; $clean = @(); ''; '==== A and B ===='
foreach ($k in $filters.Keys) { $f = @($table | Where-Object { $_.Kind -like '1053-*' -and $_.Filter -eq $k -and $_.Good }).Count; $x = @($others | Where-Object { Ran $_ $k }); "$k : fired in $f of 3; ran for others: $($x -join ', ')"; if ($f -eq 3 -and -not $x -and $k -notlike 'LabOf*') { $clean += $k } }
"controls: after $((Ran 'after' 'LabOfAfter') -or (Ran 'after' 'LabOfBinAfter')), before $((Ran 'before' 'LabOfBefore') -or (Ran 'before' 'LabOfBinBefore')), missing $((Ran 'missing' 'LabNameStr') -or (Ran 'missing' 'LabNameBin')), noprogram $((Ran 'noprogram' 'LabNameStr') -or (Ran 'noprogram' 'LabNameBin')), byhand $((Ran 'byhand' 'LabNameStr') -or (Ran 'byhand' 'LabNameBin'))"
"CLEAN: $($clean -join ', ')"; foreach ($k in $filters.Keys) { sc.exe triggerinfo $k delete | Out-Null }
if (-not $clean) { '==== no clean filter: the trigger is no way ===='; exit 0 }
# a service that listens to its own failed start
$use = $clean[0]; $own = 'Lab Self Name'; $o0 = Hex "$own`0"; $mine = @($filters[$use] | ForEach-Object { $_.Replace($n0, $o0) }); "the filter from here on: $use, for the service's own name: $mine"
Make 'LabSelf' $own 'never' 'Automatic'; Make 'LabOther' 'Lab Other' 'ok'; & $exe trigger LabSelf $guid @($mine); 'E, after the trigger was set:'; sc.exe qc LabSelf | Select-String START_TYPE; $q1 = (sc.exe qtriggerinfo LabSelf | Out-String).Trim(); $q1
function Other($when) { $w = [Diagnostics.Stopwatch]::StartNew(); $null = sc.exe start LabOther; while ((Get-Service LabOther).Status -ne 'Running' -and $w.Elapsed.TotalSeconds -lt 120) { Start-Sleep -Milliseconds 50 }; Say "another service, $when : running after $([Math]::Round($w.Elapsed.TotalSeconds, 1)) s"; Settle 'LabOther' }
''; '==== C ===='; Other 'alone'; Other 'alone'; $from = [DateTime]::UtcNow; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden; Start-Sleep 40
foreach ($n in 1..5) { Other 'while the first one tries'; Start-Sleep 17 }; while (([DateTime]::UtcNow - $from).TotalSeconds -lt 300) { Start-Sleep 1 }
$born = Lines 'LabSelf' $from 'BORN'; "starts in 5 minutes: $($born.Count)"; Events $from | Where-Object { $_.Id -eq 7000 } | ForEach-Object { $x = $_; $nx = $born | Where-Object At -gt $x.At | Select-Object -First 1; '   event {0:HH:mm:ss.fff}, the next start {1} s later' -f $x.At, $(if ($nx) { ($nx.At - $x.At).TotalSeconds } else { '-' }) }
$t0 = [DateTime]::UtcNow; Mode 'LabSelf' 'ok'; Say 'it is able to run from now on'; Start-Sleep 45; Lines 'LabSelf' $t0 '' | ForEach-Object { '   {0:HH:mm:ss.fff} {1}' -f $_.At, $_.What }; "state: $((Get-Service LabSelf).Status)"
$t0 = [DateTime]::UtcNow; $null = sc.exe stop LabSelf; Start-Sleep 90; "90 s after a stop by hand: $((Get-Service LabSelf).Status), starts since $((Lines 'LabSelf' $t0 'BORN').Count)"
Mode 'LabSelf' 'never'; $t0 = [DateTime]::UtcNow; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden; Start-Sleep 45; $b4 = (Lines 'LabSelf' $t0 'BORN').Count; $x = (sc.exe config LabSelf start= disabled | Out-String).Trim(); $t1 = [DateTime]::UtcNow; Start-Sleep 90; "switched off while it tried ($b4 starts before; $x): $((Get-Service LabSelf).Status), starts since $((Lines 'LabSelf' $t1 'BORN').Count)"
''; '==== E ===='; sc.exe config LabSelf start= auto binPath= "$exe service LabSelf" DisplayName= $own | Out-Null; sc.exe description LabSelf 'written again' | Out-Null; sc.exe failure LabSelf reset= 86400 actions= restart/5000/restart/30000/restart/60000 | Out-Null; sc.exe failureflag LabSelf 1 | Out-Null
$st = (sc.exe qc LabSelf | Select-String START_TYPE).Line.Trim(); $q2 = (sc.exe qtriggerinfo LabSelf | Out-String).Trim(); "E $(if ($st -match 'AUTO_START' -and $q1 -eq $q2) { 'GREEN' } else { "RED`n$q2" }): $st"
''; '==== L ===='; [Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'High'; Mode 'LabSelf' 'ok'; Start-Sleep 5; $from = [DateTime]::UtcNow
$sp = foreach ($i in 1..8) { $p = Start-Process powershell -WindowStyle Hidden -PassThru -ArgumentList '-NoProfile', '-Command', "`$w=[Diagnostics.Stopwatch]::StartNew();while(`$w.Elapsed.TotalSeconds -lt 700){}"; $p.PriorityClass = 'AboveNormal'; $p }; Start-Sleep 4; Start-Process sc.exe -ArgumentList 'start', 'LabSelf' -WindowStyle Hidden
while (([DateTime]::UtcNow - $from).TotalSeconds -lt 300) { Start-Sleep 2 }; $left = @($sp | Where-Object { -not $_.HasExited }).Count; $sp | Stop-Process -Force; $off = [DateTime]::UtcNow; Say "the load is off, $left of 8 were busy to its end"; Start-Sleep 90
Events $from | Where-Object { $_.Id -in 7000, 7009 } | ForEach-Object { '   {0:HH:mm:ss.fff} event {1}: {2}' -f $_.At, $_.Id, $_.Data }; Lines 'LabSelf' $from '' | ForEach-Object { '   {0:HH:mm:ss.fff} {1}{2}' -f $_.At, $_.What, $(if ($_.At -gt $off) { ', {0:n1} s after the load' -f ($_.At - $off).TotalSeconds }) }; "state at the end: $((Get-Service LabSelf).Status)"
exit 0
