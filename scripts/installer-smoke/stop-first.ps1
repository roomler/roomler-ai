# #5196 - Windows Installer looks for files in use only where a file of the package is
# open, and that look goes through every module of every process: minutes on a PC with
# many. So the package stops its own service before both looks of an update, and only
# where that spares them. Read from the verbose log: how long each InstallValidate took
# and whom it named. A hosted runner has few processes, so a look costs it about a
# second, and no look some hundredths.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"

# Somebody else's program, and what this script cannot do in PowerShell:
#   hold <file> <flag> now|stopping|alone|image   has the file open: sharing everything,
#                                     at once or from the moment the service no longer
#                                     runs; sharing nothing; or as a running program
#   scan <file> <flag> <ms> <every ms> now|image|poll|poll-away <first ms>   has it open so
#                                     long, again and again; poll: as a running program,
#                                     and as another right behind it while the service is
#                                     away; poll-away: both once more as the service stops,
#                                     the first from there until it has stopped, and when
#                                     they ran in <flag>.runs
#   quiet <flag>                      a desktop app that starts nothing of ours, and says so
#   bring <file> <flag>               starts `hold ... now`, and leaves once it holds
#   under <pid> <program> <arguments> starts it as a child of that process, with its token
#   watch <out> <stop>                every change of the service's state, with its time
#   cancel <msi> <log> <action>       a silent install, cancelled as <action> starts
$otherExe = Join-Path $env:RUNNER_TEMP 'smoke-other.exe'
@'
using System; using System.Diagnostics; using System.IO; using System.Runtime.InteropServices; using System.ServiceProcess; using System.Text; using System.Threading;
[assembly: System.Reflection.AssemblyTitle("smoke-other")]
static class P {
  delegate int Ui(IntPtr context, uint type, [MarshalAs(UnmanagedType.LPWStr)] string message);
  [DllImport("msi.dll")] static extern uint MsiSetInternalUI(uint level, IntPtr window);
  [DllImport("msi.dll", CharSet = CharSet.Unicode)] static extern IntPtr MsiSetExternalUIW(Ui handler, uint filter, IntPtr context);
  [DllImport("msi.dll", CharSet = CharSet.Unicode)] static extern uint MsiEnableLogW(uint mode, string file, uint attributes);
  [DllImport("msi.dll", CharSet = CharSet.Unicode)] static extern uint MsiInstallProductW(string package, string command);
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct StartInfo { public int cb; public string a, b, c; public int d, e, f, g, h, i, j, k; public short l, m; public IntPtr n, o, p, q; }
  [StructLayout(LayoutKind.Sequential)] struct ProcessInfo { public IntPtr process, thread; public int pid, tid; }
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessW(string app, string line, IntPtr a, IntPtr b, bool inherit, uint flags, IntPtr env, string dir, ref StartInfo start, out ProcessInfo made);
  [StructLayout(LayoutKind.Sequential)] struct StartInfoEx { public StartInfo info; public IntPtr list; }
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessW(string app, StringBuilder line, IntPtr a, IntPtr b, bool inherit, uint flags, IntPtr env, string dir, ref StartInfoEx start, out ProcessInfo made);
  [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint rights, bool inherit, int pid);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool InitializeProcThreadAttributeList(IntPtr list, int count, int flags, ref IntPtr size);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool UpdateProcThreadAttribute(IntPtr list, uint flags, IntPtr what, IntPtr value, IntPtr size, IntPtr was, IntPtr returned);
  static void Check(bool ok, string what) { if (!ok) throw new InvalidOperationException(what + ": error " + Marshal.GetLastWin32Error()); }
  static int Under(int pid, string program, string arguments) {
    try { Process.EnterDebugMode(); } catch (System.ComponentModel.Win32Exception) { } // a process of SYSTEM's needs it
    IntPtr parent = OpenProcess(0x80, false, pid), size = IntPtr.Zero, value = Marshal.AllocHGlobal(IntPtr.Size); // PROCESS_CREATE_PROCESS
    Check(parent != IntPtr.Zero, "opening process " + pid);
    Marshal.WriteIntPtr(value, parent);
    InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref size);
    var start = new StartInfoEx(); start.info.cb = Marshal.SizeOf(typeof(StartInfoEx)); start.list = Marshal.AllocHGlobal(size); ProcessInfo made;
    Check(InitializeProcThreadAttributeList(start.list, 1, 0, ref size), "the attribute list");
    Check(UpdateProcThreadAttribute(start.list, 0, (IntPtr)0x20000, value, (IntPtr)IntPtr.Size, IntPtr.Zero, IntPtr.Zero), "the parent"); // PROC_THREAD_ATTRIBUTE_PARENT_PROCESS
    // EXTENDED_STARTUPINFO_PRESENT, DETACHED_PROCESS
    Check(CreateProcessW(program, new StringBuilder("\"" + program + "\" " + arguments), IntPtr.Zero, IntPtr.Zero, false, 0x80000 | 8, IntPtr.Zero, null, ref start, out made), "starting " + program);
    return 0;
  }
  static string State() { try { return new ServiceController("Roomler").Status.ToString(); } catch (InvalidOperationException) { return "Absent"; } }
  // The file open, by this process or as a program of its own: suspended (4), so it
  // never runs a line.
  class Held : IDisposable {
    FileStream file; Process image;
    public int Pid; public bool Ended { get { return image != null && image.HasExited; } }
    public Held(string path, string how) {
      Pid = Process.GetCurrentProcess().Id;
      if (how != "image") { file = new FileStream(path, FileMode.Open, FileAccess.Read, how == "alone" ? FileShare.None : FileShare.ReadWrite | FileShare.Delete); return; }
      var start = new StartInfo(); start.cb = Marshal.SizeOf(typeof(StartInfo)); ProcessInfo made;
      if (!CreateProcessW(path, null, IntPtr.Zero, IntPtr.Zero, false, 4 | 0x08000000, IntPtr.Zero, null, ref start, out made)) throw new IOException("error " + Marshal.GetLastWin32Error());
      Pid = made.pid; image = Process.GetProcessById(made.pid);
    }
    public void Dispose() { if (file != null) file.Dispose(); if (image != null && !image.HasExited) { image.Kill(); image.WaitForExit(); } }
  }
  // One more run of the app's: there while the service stops, and <ms> longer. When it
  // had begun, when it was about to end, and the service's state then.
  static string Once(string path, int ms) {
    using (new Held(path, "image")) {
      string from = DateTime.Now.ToString("HH:mm:ss.fff ");
      while (State() == "StopPending") Thread.Sleep(1);
      Thread.Sleep(ms);
      return from + DateTime.Now.ToString("HH:mm:ss.fff ") + State();
    }
  }
  static void Say(string flag, int pid) { File.WriteAllText(flag, DateTime.Now.ToString("HH:mm:ss.fff") + " " + pid); }
  static int Main(string[] a) {
    if (a[0] == "under") {
      try { return Under(int.Parse(a[1]), a[2], a[3].Replace('\'', '"')); }
      catch (InvalidOperationException e) { Console.WriteLine(e.Message); return 4; }
    }
    if (a[0] == "hold") {
      while (a[3] == "stopping" && State() == "Running") { if (File.Exists(a[2] + ".stop")) return 2; Thread.Sleep(1); }
      using (var held = new Held(a[1], a[3])) {
        Say(a[2], held.Pid);
        while (!File.Exists(a[2] + ".stop")) Thread.Sleep(50);
        if (held.Ended) return 5;
      }
      File.WriteAllText(a[2] + ".left", "once");
      return 0;
    }
    if (a[0] == "quiet") {
      using (new EventWaitHandle(false, EventResetMode.ManualReset, "Global\\RoomlerDesktopAsksItself-" + Process.GetCurrentProcess().Id)) {
        Say(a[1], Process.GetCurrentProcess().Id);
        while (!File.Exists(a[1] + ".stop")) Thread.Sleep(50);
      }
      File.WriteAllText(a[1] + ".left", "once");
      return 0;
    }
    if (a[0] == "scan") {
      bool poll = a[5].StartsWith("poll"), away = a[5] == "poll-away";
      int times = 0, second = 0; long every = int.Parse(a[4]);
      Thread.Sleep(int.Parse(a[6])); Say(a[2], Process.GetCurrentProcess().Id);
      var clock = Stopwatch.StartNew();
      while (!File.Exists(a[2] + ".stop")) {
        // Not there for a moment while an install replaces it.
        try {
          using (new Held(a[1], poll ? "image" : a[5])) { times++; Thread.Sleep(int.Parse(a[3])); }
          if (poll && State() != "Running") using (new Held(a[1], "image")) { times++; second++; Thread.Sleep(170); }
        } catch (IOException) { } catch (UnauthorizedAccessException) { }
        long due = (clock.ElapsedMilliseconds / every + 1) * every;
        while (clock.ElapsedMilliseconds < due && !File.Exists(a[2] + ".stop")) {
          if (away && State() != "Running") {
            away = false;
            try { File.WriteAllLines(a[2] + ".runs", new[] { Once(a[1], int.Parse(a[3])), Once(a[1], 300) }); }
            catch (IOException e) { File.WriteAllText(a[2] + ".runs", "failed: " + e.Message); }
          }
          Thread.Sleep((int)Math.Min(away ? 1 : 20, Math.Max(1, due - clock.ElapsedMilliseconds)));
        }
      }
      File.WriteAllText(a[2] + ".left", times + " times, " + second + " of them right behind another");
      return 0;
    }
    if (a[0] == "bring") {
      var start = new ProcessStartInfo(Process.GetCurrentProcess().MainModule.FileName, "hold \"" + a[1] + "\" \"" + a[2] + "\" now") { UseShellExecute = false, CreateNoWindow = true };
      Process.Start(start);
      for (int i = 0; i < 400 && !File.Exists(a[2]); i++) Thread.Sleep(10);
      return File.Exists(a[2]) ? 0 : 3;
    }
    if (a[0] == "watch") {
      string was = null;
      using (var o = new StreamWriter(a[1])) {
        while (!File.Exists(a[2])) {
          string now = State();
          if (now != was) { o.WriteLine(DateTime.Now.ToString("HH:mm:ss.fff") + " " + now); o.Flush(); was = now; }
          Thread.Sleep(10);
        }
      }
      return 0;
    }
    Ui ui = delegate(IntPtr c, uint type, string message) { return message != null && message.Contains(": " + a[3] + ".") ? 2 : 1; };
    MsiSetInternalUI(2, IntPtr.Zero);
    MsiSetExternalUIW(ui, 0x100, IntPtr.Zero);
    MsiEnableLogW(0x3fff, a[2], 0);
    uint rc = MsiInstallProductW(a[1], "REBOOT=ReallySuppress");
    GC.KeepAlive(ui);
    return (int)rc;
  }
}
'@ | Set-Content -LiteralPath "$otherExe.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /r:System.ServiceProcess.dll "/out:$otherExe" "$otherExe.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
function Start-Other([string]$label, [string]$when, [string]$file = $exe) {
  $flag = Join-Path $env:RUNNER_TEMP "$label.other"
  $p = Start-Process -FilePath $otherExe -ArgumentList "hold `"$file`" `"$flag`" $when" -PassThru -WindowStyle Hidden
  $null = $p.Handle
  if ($when -ne 'stopping') { foreach ($i in 1..200) { if (Test-Path -LiteralPath $flag) { break }; Start-Sleep -Milliseconds 50 } }
  $flag
}
function Start-Scan([string]$label, [int]$long, [int]$every, [string]$how = 'now', [int]$first = 0, [string]$program = $otherExe, [int]$under = 0) {
  $flag = Join-Path $env:RUNNER_TEMP "$label.other"
  $scan = "scan '$exe' '$flag' $long $every $how $first"
  if ($under) {
    & $otherExe under $under $program $scan | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "${label}: $program could not be started as a child of process $under, so this cell proves nothing" }
  } else {
    $p = Start-Process -FilePath $program -ArgumentList $scan.Replace("'", '"') -PassThru -WindowStyle Hidden
    $null = $p.Handle
  }
  $flag
}
# Whether the program had the file open, and left by itself: nobody ended it.
function Stop-Other([string]$label, [string]$flag) {
  if (-not (Test-Path -LiteralPath $flag)) { throw "${label}: the other program never had its file open, so this cell proves nothing" }
  Write-Host "${label}: the other program has had its file open since $(Get-Content -LiteralPath $flag -Raw)"
  Set-Content -LiteralPath "$flag.stop" -Value 'stop'
  foreach ($i in 1..100) {
    if (Test-Path -LiteralPath "$flag.left") {
      $times = Get-Content -LiteralPath "$flag.left" -Raw
      Write-Host "${label}: it left by itself, after $times"
      if ($times -like '0 times*') { Add-Wrong "${label}: the other program never got its file open, so this cell proves nothing" }
      return
    }
    Start-Sleep -Milliseconds 50
  }
  Add-Wrong "${label}: the other program was ended"
}

$looked = 0.3   # seconds: no look takes some hundredths
# One run of $do, which answers an exit code: that code, the looks of its log, what our
# actions said in it, and the service's states meanwhile, until it runs again or for
# $wait seconds more.
function Measure-Run([string]$label, [scriptblock]$do, [int]$wait = 60) {
  $states = Join-Path $logDir "$label.states.txt"
  $end = Join-Path $env:RUNNER_TEMP "$label.watch-end"
  $w = Start-Process -FilePath $otherExe -ArgumentList "watch `"$states`" `"$end`"" -PassThru -WindowStyle Hidden
  foreach ($i in 1..100) { if ((Test-Path -LiteralPath $states) -and (Get-Item -LiteralPath $states).Length) { break }; Start-Sleep -Milliseconds 50 }
  $exit = & $do
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while ($clock.Elapsed.TotalSeconds -lt $wait -and (Get-Service Roomler -ErrorAction SilentlyContinue).Status -ne 'Running') { Start-Sleep -Milliseconds 100 }
  Start-Sleep -Milliseconds 100
  Set-Content -LiteralPath $end -Value 'end'; $null = $w.WaitForExit(10000)

  $lines = @(Get-Content -LiteralPath (Join-Path $logDir "$label.log"))
  $looks = @()
  $at = $null
  foreach ($line in $lines) {
    if ($line -match '\[(\d\d):(\d\d):(\d\d):(\d\d\d)\]: Doing action: (\w+)') {
      $t = [timespan]::new(0, [int]$Matches[1], [int]$Matches[2], [int]$Matches[3], [int]$Matches[4])
      if ($at) { $at.End = $t; $at.Seconds = [math]::Round(($t - $at.Start).TotalSeconds, 2); $looks += $at; $at = $null }
      if ($Matches[5] -eq 'InstallValidate') { $at = [pscustomobject]@{ Start = $t; End = $null; Seconds = $null; Named = 0 } }
    } elseif ($at -and $line -match 'is being held in use by the following process') { $at.Named++ }
  }
  $said = @($lines | Where-Object { $_ -match 'roomler_msi_ca: (stop|back):' } | ForEach-Object { $_ -replace '^.*?(roomler_msi_ca: )', '$1' })
  $away = 0.0; $first = $null; $down = $null; $downs = @()
  foreach ($s in Get-Content -LiteralPath $states) {
    $time, $state = $s -split ' '
    $t = [timespan]::Parse($time)
    if ($state -ne 'Running') { if ($null -eq $down) { $down = $t; if ($null -eq $first) { $first = $t } } }
    elseif ($null -ne $down) { $away += ($t - $down).TotalSeconds; $downs += , @($down, $t); $down = $null }
  }
  if ($null -ne $down) { $downs += , @($down, [timespan]::MaxValue) }
  # The looks that ran from end to end with the service away.
  $landed = @($looks | Where-Object { $l = $_; ($l.Named -gt 0 -or $l.Seconds -ge $looked) -and @($downs | Where-Object { $_[0] -le $l.Start -and $_[1] -ge $l.End }).Count })
  $r = [pscustomobject]@{ Landed = $landed.Count; Stops = $downs.Count; Exit = $exit; Looks = $looks; Said = $said; Away = [math]::Round($away, 1); FirstAway = $first; Runs = $null -eq $down; Lines = $lines }
  Write-Host "${label}: exit $exit; the looks: $(($looks | ForEach-Object { "$($_.Seconds) s, $($_.Named) named" }) -join ' / '); the service was away $($r.Away) s$(if (-not $r.Runs) { ', and still is' })"
  Get-Content -LiteralPath $states | ForEach-Object { Write-Host "  $_" }
  $said | ForEach-Object { Write-Host "  $_" }
  $r
}
function Assert-Looks([string]$label, $r, [int]$sections, [bool]$want) {
  if ($r.Looks.Count -ne $sections) { throw "${label}: $($r.Looks.Count) InstallValidate in the log, want $sections" }
  foreach ($l in $r.Looks) {
    $did = $l.Named -gt 0 -or $l.Seconds -ge $looked
    if ($did -ne $want) { Add-Wrong "${label}: Windows Installer $(if ($did) { 'looked' } else { 'did not look' }) for files in use ($($l.Seconds) s, $($l.Named) named)" }
  }
}
function Assert-Said([string]$label, $r, [string]$pattern) { if (-not ($r.Said -match $pattern)) { Add-Wrong "${label}: no line of ours says '$pattern'" } }
# A program among those that a line of ours names, in whatever order they came: the
# System process can have a file of ours open too, and be there first.
function Get-Among([string]$name, [string]$id = '\d+') { "[^:\r\n]*: (?:(?:(?!visits:)[^\r\n])+\), )?$name\.exe \($id, parent " }
# Whether somebody was at our files in this run, and only somebody from outside this test:
# no program of ours, none that a program of ours started, and none of this script's.
function Test-Visited($r) {
  $who = @([regex]::Matches("$($r.Said -match 'roomler_msi_ca: stop:')", '(?<=[:,] )[^:;,()]+ \(\d+, parent [^()]+\)') | ForEach-Object { $_.Value })
  $who.Count -gt 0 -and -not ($who -match 'roomler|smoke-')
}
function Assert-Runs([string]$label, $r, [string]$version) {
  if (-not $r.Runs) { Add-Wrong "${label}: the service does not run" } else { Assert-Mode $label (Get-Swap) $version }
}

# The package's own tables, changed in place: no hook in the product.
function Remove-Step([string]$path, [string]$action) { Edit-Msi $path @("DELETE FROM ``InstallExecuteSequence`` WHERE ``Action``='$action'") }
# Fails after the look and before InstallInitialize, where nothing is rolled back.
function Add-EarlyFailure([string]$path) {
  Edit-Msi $path @(
    "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Target``) VALUES ('SmokeFailsEarly', 19, 'installer-smoke ends this run here')",
    "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('SmokeFailsEarly', 'NOT UPGRADINGPRODUCTCODE', 1450)")
}
# The other program, between our action's last question and the look.
function Add-LateHolder([string]$path, [string]$flag) {
  Edit-Msi $path @(
    "INSERT INTO ``Property`` (``Property``, ``Value``) VALUES ('SMOKEOTHER', '$otherExe')",
    "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('SmokeBringsAHolder', 50, 'SMOKEOTHER', 'bring ""$exe"" ""$flag""')",
    "UPDATE ``InstallExecuteSequence`` SET ``Sequence``=1390 WHERE ``Action``='StopServiceFirst'",
    "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('SmokeBringsAHolder', 'NOT UPGRADINGPRODUCTCODE AND NOT REMOVE', 1395)")
}
$n = 0
function New-Next([string]$name) { $script:n++; New-Release "0.4.94$('{0:d2}' -f $script:n)" "$name.msi" }

$m = New-Next 'first-0'
Invoke-Msi '/i' $m (Join-Path $logDir 'first-0.log') ''
Assert-Mode 'first-0' $false '0.4.9401'

# 1. An update, with the service running: neither the new package nor the removal of the
#    old one looks, and the service is away for its own stop and start alone.
$m = New-Next 'first-1'
$r = Measure-Run 'first-1-upgrade' { Invoke-Run 'first-1-upgrade' "/i `"$m`" /qn /norestart" }
if ($r.Exit -ne 0) { Add-Wrong "first-1-upgrade: exit $($r.Exit), want 0" }
Assert-Looks 'first-1-upgrade' $r 2 $false
Assert-Said 'first-1-upgrade' $r 'the service is stopped'
Assert-Runs 'first-1-upgrade' $r '0.4.9402'

#    The control: the same package without the action. Both looks are there, and the
#    service is what they find.
$m = New-Next 'first-2'
Remove-Step $m 'StopServiceFirst'
$r = Measure-Run 'first-2-without' { Invoke-Run 'first-2-without' "/i `"$m`" /qn /norestart" }
if ($r.Exit -ne 0) { Add-Wrong "first-2-without: exit $($r.Exit), want 0" }
Assert-Looks 'first-2-without' $r 2 $true
if (@($r.Looks | Where-Object { $_.Named -lt 1 }).Count) { Add-Wrong 'first-2-without: a look named nobody, so cell 1 is no proof by the names' }
Assert-Runs 'first-2-without' $r '0.4.9403'
$installed = $m

# 2. A repair, and an update that shows its progress.
$r = Measure-Run 'first-3-repair' { Invoke-Run 'first-3-repair' "/fa `"$installed`" /qn" }
if ($r.Exit -notin 0, 3010) { Add-Wrong "first-3-repair: exit $($r.Exit)" }
Assert-Looks 'first-3-repair' $r 1 $true
Assert-Runs 'first-3-repair' $r '0.4.9403'
$m = New-Next 'first-4'
$r = Measure-Run 'first-4-passive' { Invoke-Run 'first-4-passive' "/i `"$m`" /passive /norestart" }
if ($r.Exit -ne 0) { Add-Wrong "first-4-passive: exit $($r.Exit), want 0" }
Assert-Looks 'first-4-passive' $r 2 $false
Assert-Runs 'first-4-passive' $r '0.4.9404'
$installed = $m
$r = Measure-Run 'first-4-repair' { Invoke-Run 'first-4-repair' "/fa `"$installed`" /qn" }
if ($r.Exit -notin 0, 3010) { Add-Wrong "first-4-repair: exit $($r.Exit)" }
Assert-Looks 'first-4-repair' $r 1 $false
Assert-Runs 'first-4-repair' $r '0.4.9404'

# 3. A run that ends before anything is installed, so before there is a rollback: the
#    service is started again. Each with its control, without the action that does it.
foreach ($c in @('error', 'StartServiceAfterError', 1603), @('cancel', 'StartServiceAfterCancel', 1602)) {
  foreach ($with in $true, $false) {
    $label = "first-5-$($c[0])$(if (-not $with) { '-without' })"
    $m = New-Release '0.4.9490' "$label.msi"
    if (-not $with) { Remove-Step $m $c[1] }
    if ($c[0] -eq 'error') {
      Add-EarlyFailure $m
      $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" } $(if ($with) { 60 } else { 5 })
    } else {
      $r = Measure-Run $label { & $otherExe cancel $m (Join-Path $logDir "$label.log") 'ListInstalledFiles' | Out-Host; $LASTEXITCODE } $(if ($with) { 60 } else { 5 })
    }
    if ($r.Exit -ne $c[2]) { Add-Wrong "${label}: exit $($r.Exit), want $($c[2])" }
    Assert-Said $label $r 'the service is stopped'
    if ($with) {
      Assert-Said $label $r 'back: the service runs again'
      Assert-Runs $label $r '0.4.9404'
    } else {
      if ($r.Runs) { Add-Wrong "${label}: the service runs without the action that starts it, so the cell before proves nothing" }
      Start-Service -Name Roomler
    }
  }
}

# 4. One that fails late: the rollback puts the old files back first, and what the
#    service runs at the end is the file at the path.
$m = New-Release '0.4.9490' 'first-6.msi'
Set-RefusedStep $m 'EnableSystemContext' 'enable-system-context'
$r = Measure-Run 'first-6-rollback' { Invoke-Run 'first-6-rollback' "/i `"$m`" /qn /norestart ENABLE_SYSTEM_CONTEXT=1" }
if ($r.Exit -ne 1603) { Add-Wrong "first-6-rollback: exit $($r.Exit), want 1603" }
Assert-Runs 'first-6-rollback' $r '0.4.9404'
if ((Get-ServiceFile 'first-6-rollback') -ne 'roomlerd.exe') { Add-Wrong 'first-6-rollback: the service does not run the file at the path' }
$undone = @(for ($i = 0; $i -lt $r.Lines.Count; $i++) { if ($r.Lines[$i] -match 'Executing op: .*roomlerd\.exe') { $i } })[-1]
$back = @(for ($i = 0; $i -lt $r.Lines.Count; $i++) { if ($r.Lines[$i] -match 'roomler_msi_ca: back:') { $i } })[0]
Write-Host "first-6-rollback: the last operation on roomlerd.exe is line $undone of the log, our start at the end line $back"
if (-not $undone -or -not $back -or $back -lt $undone) { Add-Wrong "first-6-rollback: the start at the end (line $back) does not come after the rollback (line $undone)" }

# 5. A service a person has stopped is not started by a run that does not go through.
Stop-Service -Name Roomler -Force
$m = New-Release '0.4.9490' 'first-7.msi'
Add-EarlyFailure $m
$r = Measure-Run 'first-7-was-stopped' { Invoke-Run 'first-7-was-stopped' "/i `"$m`" /qn /norestart" } 5
if ($r.Exit -ne 1603) { Add-Wrong "first-7-was-stopped: exit $($r.Exit), want 1603" }
if ((Get-Service Roomler).Status -ne 'Stopped') { Add-Wrong "first-7-was-stopped: the service is $((Get-Service Roomler).Status)" }
Start-Service -Name Roomler

# 6. A program of somebody else's that has roomlerd.exe open brings the looks back,
#    whatever the service does. Then the service runs through them, as it did before:
#    over a plain handle, over a running program of that file that is not the service's,
#    and over a handle that shares nothing, where no version of ours can install. That one
#    is on roomler.exe: the service has roomlerd.exe open itself for as long as it runs, so
#    nobody else has it alone.
foreach ($h in @('now', 'smoke-other', @(0, 3010)), @('image', 'roomlerd', @(0, 3010)), @('alone', 'smoke-other', @(1603))) {
  $label = "first-8-held-$($h[0])"
  $was = "0.4.94$('{0:d2}' -f $n)"
  $m = if ($h[0] -eq 'alone') { New-Release '0.4.9490' "$label.msi" } else { New-Next $label }
  $file = if ($h[0] -eq 'alone') { Join-Path (Split-Path -Parent $exe) 'roomler.exe' } else { $exe }
  $flag = Start-Other $label $h[0] $file
  $holder = (Get-Content -LiteralPath $flag -Raw).Split(' ')[1]
  $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
  Stop-Other $label $flag
  if ($r.Exit -notin $h[2]) { Add-Wrong "${label}: exit $($r.Exit), want $($h[2] -join ' or ')" }
  Assert-Looks $label $r 2 $true
  Assert-Said $label $r "another program has had files of ours open$(Get-Among $h[1] $holder)"
  if ($r.FirstAway -and $r.FirstAway -lt $r.Looks[1].End) { Add-Wrong "${label}: the service was away from $($r.FirstAway), and the last look ended at $($r.Looks[1].End)" }
  Assert-Runs $label $r $(if ($h[0] -eq 'alone') { $was } else { "0.4.94$('{0:d2}' -f $n)" })
}

# 7. The same program comes while the service stops, after we asked: the second question
#    finds it, and the service runs again before the look.
$m = New-Next 'first-9'
$flag = Start-Other 'first-9-came' 'stopping'
$r = Measure-Run 'first-9-came' { Invoke-Run 'first-9-came' "/i `"$m`" /qn /norestart" }
Stop-Other 'first-9-came' $flag
if ($r.Exit -notin 0, 3010) { Add-Wrong "first-9-came: exit $($r.Exit)" }
Assert-Looks 'first-9-came' $r 2 $true
Assert-Said 'first-9-came' $r 'with the service stopped, a file of ours is open: .*smoke-other.*the service runs again'
Assert-Runs 'first-9-came' $r '0.4.9407'

# 8. It comes in the moment between the second question and the look, which this puts
#    there. The service is away for both looks, and back at the end, whichever that is.
foreach ($fails in $false, $true) {
  $label = "first-10-between$(if ($fails) { '-fails' })"
  $flag = Join-Path $env:RUNNER_TEMP "$label.other"
  if ($fails) { $m = New-Release '0.4.9490' "$label.msi"; Add-EarlyFailure $m } else { $m = New-Next $label }
  Add-LateHolder $m $flag
  $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
  Stop-Other $label $flag
  if ($fails) {
    if ($r.Exit -ne 1603) { Add-Wrong "${label}: exit $($r.Exit), want 1603" }
    Assert-Looks $label $r 1 $true
    Assert-Said $label $r 'back: the service runs again'
  } else {
    if ($r.Exit -notin 0, 3010) { Add-Wrong "${label}: exit $($r.Exit)" }
    Assert-Looks $label $r 2 $true
  }
  if ($r.FirstAway -gt $r.Looks[0].Start) { Add-Wrong "${label}: the service ran into the look, so this is not the cell it is meant to be" }
  Assert-Runs $label $r '0.4.9408'
}

# 9. A scanner that opens roomlerd.exe for a moment again and again is there at the look
#    too, or it is not: nobody can say. So the service runs through both looks, and
#    stops once, for its own step.
foreach ($s in @(50, 300, 'has had files of ours open for'), @(100, 2500, 'opens a file of ours again and again')) {
  $label = "first-13-scan-$($s[0])-of-$($s[1])"
  $m = New-Next $label
  $flag = Start-Scan $label $s[0] $s[1]
  $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
  Stop-Other $label $flag
  if ($r.Exit -notin 0, 3010) { Add-Wrong "${label}: exit $($r.Exit)" }
  Assert-Said $label $r "another program $($s[2])$(Get-Among 'smoke-other')"
  if ($r.Stops -ne 1 -or $r.Landed) { Add-Wrong "${label}: the service stopped $($r.Stops) times, with $($r.Landed) looks while it was away" }
  Assert-Runs $label $r "0.4.94$('{0:d2}' -f $n)"
}

# 10. The desktop app of a signed-in person, before #5204, runs roomlerd.exe for its state,
#     every 10 s, for as little as 12 ms, and twice where the service is away. The action sees each of
#     them, and the stop and both looks go between two. Here a run lasts some 45 ms, and the
#     first comes while the action watches. After an install or an update it is the
#     service's host that has started the app: then these runs come from the host too,
#     through the app, and are still not the service's. The host starts it only for
#     somebody who is signed in, so here this script makes the app the host's child.
$app = Join-Path $env:RUNNER_TEMP 'roomler-desktop.exe'
Copy-Item -LiteralPath $otherExe -Destination $app -Force
foreach ($by in 'script', 'service') {
  $label = "first-14-app-of-the-$by"
  $m = New-Next $label
  $parent = if ($by -eq 'service') { Get-ServicePid } else { $PID }
  $flag = Start-Scan $label 40 10000 'poll' 2000 $app $(if ($by -eq 'service') { $parent } else { 0 })
  $is = @(Get-CimInstance Win32_Process -Filter "Name='roomler-desktop.exe'" -OperationTimeoutSec 30)
  Write-Host "${label}: the app is process $($is.ProcessId -join ', '), and its parent $($is.ParentProcessId -join ', '); want $parent"
  if ($is.Count -ne 1 -or $is[0].ParentProcessId -ne $parent) { Add-Wrong "${label}: the app is not a child of process $parent, so this cell proves nothing" }
  $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
  Stop-Other $label $flag
  if ($r.Exit -notin 0, 3010) { Add-Wrong "${label}: exit $($r.Exit)" }
  Assert-Looks $label $r 2 $false
  Assert-Said $label $r 'the service is stopped.*at our files meanwhile: .*roomlerd\.exe \(\d+, parent roomler-desktop\.exe\)'
  if ($r.Stops -ne 1) { Add-Wrong "${label}: the service stopped $($r.Stops) times" }
  Assert-Runs $label $r "0.4.94$('{0:d2}' -f $n)"
  $null = Wait-Process -Name 'roomler-desktop' -Timeout 10 -ErrorAction SilentlyContinue
}

#     Such an app with its two runs as the service stops. The first begins while it stops
#     and ends once it has stopped, so the action's question then finds it, however soon it
#     comes. The looks begin a second behind the end of the second.
$label = 'first-15-app-while-away'
$m = New-Next $label
$flag = Start-Scan $label 40 10000 'poll-away' 2000 $app
$r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
Stop-Other $label $flag
if ($r.Exit -notin 0, 3010) { Add-Wrong "${label}: exit $($r.Exit)" }
Assert-Looks $label $r 2 $false
$runs = @(Get-Content -LiteralPath "$flag.runs" -ErrorAction SilentlyContinue)
$runs | ForEach-Object { Write-Host "${label}: a run of the app's, from, to, the service: $_" }
if ($runs.Count -ne 2 -or @($runs -match '^\S+ \S+ Stopped$').Count -ne 2) {
  Add-Wrong "${label}: the app did not make its two runs with the service away, so this cell proves nothing"
} else {
  $behind = [math]::Round(($r.Looks[0].Start - [timespan]::Parse($runs[1].Split(' ')[1])).TotalSeconds, 2)
  $gone = [regex]::Match("$($r.Said)", 'its processes were gone ([\d.]+) s later').Groups[1].Value
  Write-Host "${label}: the looks began $behind s behind the second run"
  if ($behind -lt 0.9 -or -not $gone -or [double]$gone -lt 1) { Add-Wrong "${label}: the looks began $behind s behind the app's second run, and '$gone' s after the stop: the action did not wait for both runs" }
}
if ($r.Stops -ne 1) { Add-Wrong "${label}: the service stopped $($r.Stops) times" }
Assert-Runs $label $r "0.4.94$('{0:d2}' -f $n)"
$null = Wait-Process -Name 'roomler-desktop' -Timeout 10 -ErrorAction SilentlyContinue

#     The app since #5204 asks the service manager itself and says so: nothing is waited for
#     but the short watch. One that says nothing and shows no run is watched for 22 s.
#     Another program can open a file of ours for a moment while the action watches. Then the
#     action watches 11 s more, as it should, and the run does not show what an app alone
#     does. So it is made again, three runs at most. Any program can be that visitor, so there
#     is no list of names; one that comes every time is no chance, and red.
foreach ($try in 1..3) {
  $label = "first-16-app-asks-itself$(if ($try -gt 1) { "-$try" })"
  $m = New-Next $label
  $flag = Join-Path $env:RUNNER_TEMP "$label.other"
  $null = (Start-Process -FilePath $app -ArgumentList "quiet `"$flag`"" -PassThru -WindowStyle Hidden).Handle
  foreach ($i in 1..200) { if (Test-Path -LiteralPath $flag) { break }; Start-Sleep -Milliseconds 50 }
  $r = Measure-Run $label { Invoke-Run $label "/i `"$m`" /qn /norestart" }
  if (-not (Get-Process -Name 'roomler-desktop' -ErrorAction SilentlyContinue)) { Add-Wrong "${label}: the app did not run through the install, so this cell proves nothing" }
  Stop-Other $label $flag
  $visited = Test-Visited $r
  # One who stays is there at the look too, and the service runs through it (cell 6).
  $stayed = $visited -and -not ($r.Said -match 'stop: the service is stopped')
  if ($r.Exit -notin $(if ($stayed) { 0, 3010 } else { 0 })) { Add-Wrong "${label}: exit $($r.Exit), want 0" }
  Assert-Looks $label $r 2 $stayed
  Assert-Runs $label $r "0.4.94$('{0:d2}' -f $n)"
  $null = Wait-Process -Name 'roomler-desktop' -Timeout 10 -ErrorAction SilentlyContinue
  if (-not $visited) {
    Assert-Said $label $r 'the service is stopped.*at our files meanwhile: nobody else\)'
    $all = [regex]::Match("$($r.Said)", '([\d.]+) s in all').Groups[1].Value
    if (-not $all -or [double]$all -ge 6) { Add-Wrong "${label}: the action watched for '$all' s, want about 3" }
    break
  }
  if ($try -lt 3) { Write-Host "::notice title=#5196 a run made again::${label}: another program opened a file of ours as the action watched, as its line above says" }
  else { Add-Wrong "${label}: another program was at our files in each of the three runs, as their lines say, so this cell proves nothing" }
}

# 11. An install started without an administrator's rights, which policy lets through: our
#    action runs with the rights of whoever started it, and those do not stop a service.
#    Everything goes as it did before.
$policies = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Installer', 'HKCU:\SOFTWARE\Policies\Microsoft\Windows\Installer'
foreach ($k in $policies) {
  if (-not (Test-Path -LiteralPath $k)) { New-Item -Path $k -Force | Out-Null }
  New-ItemProperty -LiteralPath $k -Name AlwaysInstallElevated -PropertyType DWord -Value 1 -Force | Out-Null
}
New-ItemProperty -LiteralPath $policies[0] -Name DisableMSI -PropertyType DWord -Value 0 -Force | Out-Null
$m = New-Next 'first-11-no-right'
$r = Measure-Run 'first-11-no-right' {
  $log = Join-Path $logDir 'first-11-no-right.log'
  runas.exe /trustlevel:0x20000 "msiexec.exe /i $m /qn /norestart /l*v $log" | Out-Host
  $code = -1
  foreach ($i in 1..120) {
    Start-Sleep -Milliseconds 500
    if (-not (Test-Path -LiteralPath $log)) { continue }
    $last = @(Get-Content -LiteralPath $log -Tail 3) -match 'MSI \(c\).*MainEngineThread is returning (\d+)'
    if ($last) { $code = [int]([regex]::Match($last[-1], 'returning (\d+)').Groups[1].Value); break }
  }
  $code
}
foreach ($k in $policies) { Remove-ItemProperty -LiteralPath $k -Name AlwaysInstallElevated }
Remove-ItemProperty -LiteralPath $policies[0] -Name DisableMSI
if ($r.Exit -ne 0) { Add-Wrong "first-11-no-right: exit $($r.Exit), want 0" }
Assert-Said 'first-11-no-right' $r 'no right to stop the service'
if ($r.Looks.Count -eq 2) { Assert-Looks 'first-11-no-right' $r 2 $true } else { Add-Wrong "first-11-no-right: $($r.Looks.Count) looks in the log, want 2" }
Assert-Runs 'first-11-no-right' $r "0.4.94$('{0:d2}' -f $n)"

# 12. An uninstall is as it was: the service's own step stops and removes it.
$r = Measure-Run 'first-12-uninstall' { Invoke-Run 'first-12-uninstall' "/x `"$m`" /qn /norestart" } 0
if ($r.Exit -notin 0, 3010) { Add-Wrong "first-12-uninstall: exit $($r.Exit)" }
if ($r.Said) { Add-Wrong "first-12-uninstall: $($r.Said -join '; ')" }
if (Get-Service Roomler -ErrorAction SilentlyContinue) { Add-Wrong 'first-12-uninstall: the service is still there' }

if ($wrong) { throw "#5196: $($wrong -join ' | ')" }
Write-Host 'OK: no look for files in use where our own service was the only one, and the service comes back from every run'
exit 0   # not the code of the last program a cell ran
