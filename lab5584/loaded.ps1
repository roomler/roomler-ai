# loaded.ps1 -Who old|new -What rows|quiet|bound (#5584, throwaway): the installed service, its rule taken out, a start under load. Bars: loaded-bars.txt
param([string]$Who, [string]$What = 'rows', [int]$M = 5, [int]$O = 2)
$ErrorActionPreference = 'Stop'; $pf = "$env:ProgramFiles\Roomler"; $exe = "$pf\roomlerd.exe"; $name = 'Roomler UDP-In (roomlerd)'; $gone = 'D:\before\roomlerd.exe'
Get-Content lab5584/loaded-bars.txt
function Say($s) { "{0:HH:mm:ss.fff} {1}" -f [DateTime]::UtcNow, $s }
Add-Type -TypeDefinition @'
using System; using System.Collections.Generic; using System.Diagnostics; using System.Runtime.InteropServices; using System.Threading; using Microsoft.Win32;
public class Eye { // above everything: raises our programs from their birth, and reads the store
  public static List<string> Seen = new List<string>(); public static volatile bool Stop, HoldNext; public static volatile int Held; public static DateTime Born, HeldAt; [DllImport("ntdll.dll")] static extern int NtSuspendProcess(IntPtr p); public static string Name, Mine, Gone; static Thread t;
  public static string Store() { int mine = 0, old = 0, other = 0; using (var k = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules")) foreach (var n in k.GetValueNames()) { var v = k.GetValue(n, null, RegistryValueOptions.DoNotExpandEnvironmentNames) as string; if (v == null || !v.Contains("|Name=" + Name + "|")) continue; var l = v.ToLowerInvariant(); if (l.Contains("|app=" + Mine.ToLowerInvariant() + "|")) mine++; else if (l.Contains("|app=" + Gone.ToLowerInvariant() + "|")) old++; else other++; } return "ours " + mine + " old " + old + " other " + other; }
  public static void Go() { Stop = false; Born = DateTime.MinValue; Seen.Clear(); var done = new HashSet<int>(); string last = ""; DateTime look = DateTime.MinValue;
    t = new Thread(() => { while (!Stop) { if (HoldNext) foreach (var p in Process.GetProcessesByName("netsh")) { if (HoldNext) try { if (NtSuspendProcess(p.Handle) == 0) { HoldNext = false; HeldAt = DateTime.UtcNow; Held = p.Id; } } catch {} p.Dispose(); } foreach (var p in Process.GetProcessesByName("roomlerd")) { if (done.Add(p.Id)) { try { p.PriorityClass = ProcessPriorityClass.High; } catch {} if (Born == DateTime.MinValue) Born = DateTime.UtcNow; } p.Dispose(); }
        if ((DateTime.UtcNow - look).TotalMilliseconds >= 100) { look = DateTime.UtcNow; string s; try { s = Store(); } catch (Exception e) { s = "not read: " + e.Message; } if (s != last) { last = s; lock (Seen) Seen.Add(look.ToString("o") + "\t" + s); } } Thread.Sleep(10); } });
    t.Priority = ThreadPriority.Highest; t.Start(); }
  public static void End() { Stop = true; t.Join(); }
  // the start is asked for by this process itself: sc.exe is a console program, and its console would wait for the load's end
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenSCManagerW(string m, string d, uint access);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenServiceW(IntPtr m, string n, uint access);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool StartServiceW(IntPtr s, uint n, IntPtr a);
  [DllImport("kernel32.dll")] static extern bool GetSystemTimes(out long i, out long k, out long u);
  public static volatile string Said; static readonly IntPtr svc = OpenServiceW(OpenSCManagerW(null, null, 1), "Roomler", 0x14);
  public static void Ask() { Said = "no answer yet"; var q = new Thread(() => { var w = Stopwatch.StartNew(); bool ok = StartServiceW(svc, 0, IntPtr.Zero); int e = LastError(); Said = (ok ? "started" : "error " + e) + " after " + Math.Round(w.Elapsed.TotalSeconds, 1) + " s"; }); q.Priority = ThreadPriority.Highest; q.Start(); }
  static int LastError() { return new System.ComponentModel.Win32Exception().NativeErrorCode; }
  public static long[] Times() { long i, k, u; GetSystemTimes(out i, out k, out u); return new long[] { i, k + u }; } }
'@
[Eye]::Name = $name; [Eye]::Mine = $exe; [Eye]::Gone = $gone
[Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'RealTime'
auditpol.exe /set /subcategory:'{0CCE922B-69AE-11D9-BED3-505054503030}' /success:enable | Out-Null; auditpol.exe /set /subcategory:'{0CCE922C-69AE-11D9-BED3-505054503030}' /success:enable | Out-Null
New-Item -Force 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\Audit' | Out-Null; Set-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\Audit' ProcessCreationIncludeCmdLine_Enabled 1 -Type DWord
wevtutil.exe sl Security /ms:536870912
"installed: $((Get-Item $exe).VersionInfo.ProductVersion), sha256 $((Get-FileHash $exe).Hash)"; sc.exe qc Roomler | Select-Object -Skip 2; "processors: $env:NUMBER_OF_PROCESSORS"
function Stop-It { sc.exe stop Roomler | Out-Null; $w = [Diagnostics.Stopwatch]::StartNew(); while (((Get-Service Roomler).Status -ne 'Stopped' -or (Get-Process roomlerd, netsh -EA SilentlyContinue)) -and $w.Elapsed.TotalSeconds -lt 60) { Start-Sleep -Milliseconds 200 }; Get-Process roomlerd, netsh -EA SilentlyContinue | Stop-Process -Force }
function Calls($from) { # every netsh since then: its line, its birth and its end
  $b = @(Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = 4688; StartTime = $from } -EA SilentlyContinue | ForEach-Object { $x = ([xml]$_.ToXml()).Event.EventData.Data; [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); Id = ($x | Where-Object Name -eq 'NewProcessId').'#text'; File = ($x | Where-Object Name -eq 'NewProcessName').'#text'; Line = ($x | Where-Object Name -eq 'CommandLine').'#text'; End = $null; Code = $null } } | Where-Object { $_.File -like '*\netsh.exe' } | Sort-Object At)
  $e = @(Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = 4689; StartTime = $from } -EA SilentlyContinue | ForEach-Object { $x = ([xml]$_.ToXml()).Event.EventData.Data; [pscustomobject]@{ At = $_.TimeCreated.ToUniversalTime(); Id = ($x | Where-Object Name -eq 'ProcessId').'#text'; File = ($x | Where-Object Name -eq 'ProcessName').'#text'; Code = ($x | Where-Object Name -eq 'Status').'#text' } } | Where-Object { $_.File -like '*\netsh.exe' } | Sort-Object At)
  foreach ($c in $b) { $z = $e | Where-Object { $_.Id -eq $c.Id -and $_.At -ge $c.At } | Select-Object -First 1; if ($z) { $c.End = $z.At; $c.Code = $z.Code } }; $b }
# eight programs that only count, with no console of their own
Set-Content spin.cs 'class S { static void Main() { var w = System.Diagnostics.Stopwatch.StartNew(); while (w.Elapsed.TotalSeconds < 600) { } } }'; & "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$PWD\spin.exe" spin.cs; if (-not (Test-Path spin.exe)) { 'VOID: no load'; exit 0 }
$rows = @()
function Row($kind, $n) {
  Stop-It; $null = netsh.exe advfirewall firewall delete rule "name=$name"; if ($kind -eq 'O') { $null = netsh.exe advfirewall firewall add rule "name=$name" dir=in action=allow protocol=udp "program=$gone" }; Start-Sleep 1
  $before = [Eye]::Store(); $want = if ($kind -eq 'O') { 'ours 0 old 1 other 0' } else { 'ours 0 old 0 other 0' }; $load = $kind -in 'M', 'O'; $sp = @()
  $from = Get-Date; [Eye]::Go(); if ($load) { $sp = foreach ($i in 1..8) { $p = Start-Process "$PWD\spin.exe" -PassThru; $p.PriorityClass = 'AboveNormal'; $p }; Start-Sleep 4 }
  $asked = [DateTime]::UtcNow; $b0 = [Eye]::Times(); [Eye]::Ask()
  $left = 8; if ($load) { while (([DateTime]::UtcNow - $asked).TotalSeconds -lt 90) { Start-Sleep -Milliseconds 100 }; $left = @($sp | Where-Object { -not $_.HasExited }).Count; $b1 = [Eye]::Times(); $sp | Stop-Process -Force; $off = [DateTime]::UtcNow; Start-Sleep 60 } else { $off = $asked; Start-Sleep 20 }
  $back = $null; if ($kind -eq 'L') { $null = netsh.exe advfirewall firewall delete rule "name=$name"; $out = [DateTime]::UtcNow; $w = [Diagnostics.Stopwatch]::StartNew(); while ($w.Elapsed.TotalSeconds -lt 90) { Start-Sleep -Milliseconds 200; if (-not $back -and [Eye]::Store() -like 'ours 1 *') { $back = [Math]::Round($w.Elapsed.TotalSeconds, 1) } } }
  $end = [Eye]::Store(); [Eye]::End(); $born = if ([Eye]::Born -gt [DateTime]::MinValue) { [Math]::Round(([Eye]::Born - $asked).TotalSeconds, 1) } else { $null }; Start-Sleep 2
  $calls = @(Calls $from); $mine = @($calls | Where-Object { $kind -ne 'L' -or $_.At -lt $out.AddSeconds(-1) -or $_.At -gt $out.AddSeconds(1) })
  $beside = 0; for ($i = 1; $i -lt $mine.Count; $i++) { for ($j = 0; $j -lt $i; $j++) { if (-not $mine[$j].End -or $mine[$j].End -gt $mine[$i].At) { $beside++; break } } }
  $void = if ($before -ne $want) { "the store before: $before" } elseif ($left -ne 8) { "$left of 8 busy to the end" } elseif ($null -eq $born) { 'no process of the service' } elseif ($load -and $born -gt 30) { 'the service was born too late for the load' } else { '' }
  ''; Say "ROW $Who $kind$n $(if ($void) { "VOID $void" }) | before: $before | service born $born s after it was asked for ($([Eye]::Said)) | $(if ($load) { "idle $([Math]::Round(100.0 * ($b1[0] - $b0[0]) / ($b1[1] - $b0[1] + 1.0), 1)) %, " })load off at $([Math]::Round(($off - $asked).TotalSeconds, 1)) s | AT THE END: $end | netsh $($mine.Count), beside another $beside$(if ($kind -eq 'L') { " | back after $back s" })"
  [Eye]::Seen | ForEach-Object { $a = $_ -split "`t"; "   store {0,7:n1} s  {1}" -f ([DateTime]::Parse($a[0], $null, 'RoundtripKind') - $asked).TotalSeconds, $a[1] }
  $mine | ForEach-Object { "   netsh {0,7:n1} s  ended {1}, code {2}: {3}" -f ($_.At - $asked).TotalSeconds, $(if ($_.End) { '{0:n1} s' -f ($_.End - $asked).TotalSeconds } else { 'not' }), $_.Code, ($_.Line -replace '^.*advfirewall firewall ', '') }
  Get-ChildItem "$env:ProgramData\roomler\roomler\service-logs\roomlerd-service.log*" -EA SilentlyContinue | Get-Content | Select-String -Pattern 'firewall' | Where-Object { $m = [regex]::Match($_.Line, '\d{4}-\d\d-\d\dT[\d:.]+Z'); $m.Success -and [DateTime]::Parse($m.Value, $null, 'RoundtripKind') -ge $asked.AddSeconds(-1) } | ForEach-Object { "   log  $($_.Line.Substring(0, [Math]::Min(330, $_.Line.Length)))" }
  $script:rows += [pscustomobject]@{ Kind = $kind; Void = $void; End = $end; Calls = $mine.Count; Deletes = @($mine | Where-Object { $_.Line -match ' delete rule ' }).Count; Beside = $beside; Back = $back } }
$good = 'ours 1 old 0 other 0'
function Counted { @($script:rows | Where-Object { -not $_.Void }) }
if ($What -eq 'quiet') { # one loaded start that counts, then 12 minutes in which nobody touches the service: no load, the store read every 100 ms, so past both of its later looks
  foreach ($n in 1..3) { Row 'M' $n; if (@(Counted).Count) { break } }
  $from = Get-Date; [Eye]::Go(); $t0 = [DateTime]::UtcNow; Start-Sleep 720; $z = [Eye]::Store(); [Eye]::End(); $zn = @(Calls $from); ''; Say "ROW $Who Z | 12 minutes after the end of that row | service $((Get-Service Roomler).Status) | $z | netsh in that time $($zn.Count)"
  [Eye]::Seen | ForEach-Object { $a = $_ -split "`t"; "   store {0,7:n1} s  {1}" -f ([DateTime]::Parse($a[0], $null, 'RoundtripKind') - $t0).TotalSeconds, $a[1] }; $zn | ForEach-Object { "   netsh {0,7:n1} s, code {1}: {2}" -f ($_.At - $t0).TotalSeconds, $_.Code, ($_.Line -replace '^.*advfirewall firewall ', '') }
  "==== $Who, quiet: G6 $(if (-not @(Counted).Count) { 'VOID' } elseif ($Who -eq 'old') { 'shown' } elseif ($z -eq $good) { 'GREEN' } else { 'RED' }): 12 minutes later $z ===="; Stop-It; exit 0 }
if ($What -eq 'bound') { # no load: the first netsh of a start is held still and never goes on by itself
  foreach ($n in 1..8) { Stop-It; $null = netsh.exe advfirewall firewall delete rule "name=$name"; Start-Sleep 1; $from = Get-Date; [Eye]::Held = 0; [Eye]::HoldNext = $true; [Eye]::Go(); $asked = [DateTime]::UtcNow; [Eye]::Ask(); Start-Sleep 5; if ([Eye]::Held -and (Get-Process -Id ([Eye]::Held) -EA SilentlyContinue) -and [Eye]::Store() -like 'ours 0 *') { break }; [Eye]::HoldNext = $false; [Eye]::End(); "try $n : the netsh was not met in time" ; [Eye]::Held = 0 }
  if (-not [Eye]::Held) { "==== G7 VOID: no netsh was held ===="; exit 0 }
  Say "netsh $([Eye]::Held) is held still, $([Math]::Round(([Eye]::HeldAt - $asked).TotalSeconds, 2)) s after the start was asked for"; Start-Sleep 690; $z = [Eye]::Store(); [Eye]::End(); Start-Sleep 2; $bn = @(Calls $from)
  [Eye]::Seen | ForEach-Object { $a = $_ -split "`t"; "   store {0,7:n1} s  {1}" -f ([DateTime]::Parse($a[0], $null, 'RoundtripKind') - $asked).TotalSeconds, $a[1] }; $bn | ForEach-Object { "   netsh {0,7:n1} s  ended {1}, code {2}: {3}" -f ($_.At - $asked).TotalSeconds, $(if ($_.End) { '{0:n1} s' -f ($_.End - $asked).TotalSeconds } else { 'not' }), $_.Code, ($_.Line -replace '^.*advfirewall firewall ', '') }
  $life = if ($bn.Count -and $bn[0].End) { ($bn[0].End - $bn[0].At).TotalSeconds } else { -1 }; $next = if ($bn.Count -gt 1) { ($bn[1].At - $bn[0].End).TotalSeconds } else { -1 }
  "==== $Who, bound: G7 $(if ($life -ge 595 -and $life -le 660 -and $next -ge 0 -and $next -le 60 -and $z -eq $good) { 'GREEN' } else { 'RED' }): the held netsh lived $([Math]::Round($life, 1)) s, the next one began $([Math]::Round($next, 1)) s after its end, at the end $z ===="; Stop-It; exit 0 }
foreach ($n in 1..$M) { Row 'M' $n }; if ($O) { foreach ($n in 1..$O) { Row 'O' $n } }; Row 'C' 1; Row 'L' 1; Stop-It
$c = @($rows | Where-Object { -not $_.Void }); $m_ = @($c | Where-Object Kind -eq 'M'); $has = @($m_ | Where-Object End -eq $good).Count; $none = @($m_ | Where-Object { $_.End -like 'ours 0 *' }).Count
''; "==== $Who ===="; $rows | Format-Table | Out-String
if ($m_.Count -lt [Math]::Min(4, $M)) { "VOID: $($m_.Count) M rows count" } elseif ($Who -eq 'old') { "R1 $(if ($none -ge [Math]::Min(4, $M)) { 'the fault shows' } else { 'THE FAULT DOES NOT SHOW' }): no rule of ours at the end in $none of $($m_.Count)" } else {
  "G1 $(if ($has -eq $m_.Count) { 'GREEN' } else { 'RED' }): exactly one rule of ours at the end in $has of $($m_.Count)"
  $o_ = @($c | Where-Object Kind -eq 'O'); "G2 $(if (-not $o_) { 'VOID' } elseif (@($o_ | Where-Object End -ne $good).Count) { 'RED' } else { 'GREEN' }): $(@($o_ | Where-Object End -eq $good).Count) of $($o_.Count)"
  "G3 $(if (@($c | Where-Object Beside -gt 0).Count) { 'RED' } else { 'GREEN' })"; "G4 $(if (@($c | Where-Object { $_.Kind -in 'M', 'C' -and $_.Deletes }).Count) { 'RED' } else { 'GREEN' })"
  $l_ = @($c | Where-Object Kind -eq 'L'); "G5 $(if (-not $l_) { 'VOID' } elseif ($l_[0].Back -and $l_[0].Back -le 75) { 'GREEN' } else { 'RED' }): back after $($l_.Back) s" }
exit 0
