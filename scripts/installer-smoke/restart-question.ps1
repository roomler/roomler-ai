# #5216 - a restart is asked for only where a file waits for one. Windows Installer notes
# that Windows has to restart as it leaves the old roomlerd.exe to the next boot, and our
# later step takes that delete out again. The note stayed: a start with windows asked the
# person for a restart, and a silent one ended 3010, over a file that somebody had open
# for a moment. DropNeedlessRestart takes the note back, and only then.
# Red and green are the same package, without and with that one step. Every reason of the
# step's to leave the note has a cell too: a file of ours that waits, a file that was moved
# aside, another program's entry, a list that cannot be read and a REBOOT=Force.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
. "$PSScriptRoot\chance-3010.ps1"
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5216, a restart nobody needs::$what" }

# Somebody else's program, and the person at the screen. A program with no window and no
# console, or Windows Installer would ask about it as a program that has to be closed.
#   hold <file> <flag> <msi log> <our steps' logs> moment|end|now   opens the file to read
#          it, sharing read only: as our own look at who has it open is over, right before
#          the old product's removal deletes it (now: at once). Until that delete is left to
#          the boot, or to the end. Two more words say what else comes about in that moment:
#          came <file>  another program leaves its file to the boot, and one more, <file>.2,
#                       in the second list
#          unread       the second list is no list any more
#   image <file> <flag>     the file as a running program: suspended, so it never runs a line
#   person <out> <flag>     writes down every question of Windows Installer's, and says No
$helper = Join-Path $env:RUNNER_TEMP 'smoke-asked.exe'
@'
using System; using System.Collections.Generic; using System.Diagnostics; using System.IO; using System.Runtime.InteropServices; using System.Text; using System.Threading;
[assembly: System.Reflection.AssemblyTitle("smoke-asked")]
static class P {
  delegate bool Each(IntPtr window, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr window, Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr window, StringBuilder text, int size);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr w, IntPtr l);
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct StartInfo { public int cb; public string a, b, c; public int d, e, f, g, h, i, j, k; public short l, m; public IntPtr n, o, p, q; }
  [StructLayout(LayoutKind.Sequential)] struct ProcessInfo { public IntPtr process, thread; public int pid, tid; }
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessW(string app, string line, IntPtr a, IntPtr b, bool inherit, uint flags, IntPtr env, string dir, ref StartInfo start, out ProcessInfo made);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool MoveFileExW(string from, string to, uint how);
  static string Now() { return DateTime.UtcNow.ToString("HH:mm:ss.fff "); }

  const string BootKey = @"SYSTEM\CurrentControlSet\Control\Session Manager";
  // How often a delete of the file waits for the boot.
  static int Deletes(string file) {
    int n = 0;
    using (var key = Microsoft.Win32.Registry.LocalMachine.OpenSubKey(BootKey))
      foreach (var name in new[] { "PendingFileRenameOperations", "PendingFileRenameOperations2" }) {
        var ops = key.GetValue(name) as string[]; if (ops == null) continue;
        for (int i = 0; i + 1 < ops.Length; i += 2) if (ops[i + 1] == "" && ops[i].EndsWith(file, StringComparison.OrdinalIgnoreCase)) n++;
      }
    return n;
  }
  static string Also(string what, string file) {
    const string second = "PendingFileRenameOperations2";
    using (var key = Microsoft.Win32.Registry.LocalMachine.OpenSubKey(BootKey, true)) {
      if (what == "unread") {
        key.SetValue(second, "no list", Microsoft.Win32.RegistryValueKind.String);
        return "the second list is no list now";
      }
      if (!MoveFileExW(file, null, 4)) return "error " + Marshal.GetLastWin32Error() + ": " + file + " is not left to the boot";
      var ops = new List<string>((key.GetValue(second) as string[]) ?? new string[0]);
      ops.Add(@"\??\" + file + ".2"); ops.Add("");
      key.SetValue(second, ops.ToArray(), Microsoft.Win32.RegistryValueKind.MultiString);
      return "another program left two files to the boot";
    }
  }
  // The lines that came since the last look into a file others still write.
  static string News(string path, Dictionary<string, long> read) {
    try {
      using (var f = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete)) {
        long at; read.TryGetValue(path, out at);
        if (f.Length <= at) return "";
        f.Position = at;
        var bytes = new byte[f.Length - at]; int n = f.Read(bytes, 0, bytes.Length);
        read[path] = at + n;
        return Encoding.ASCII.GetString(bytes, 0, n).Replace("\0", "");
      }
    } catch (IOException) { return ""; } catch (UnauthorizedAccessException) { return ""; }
  }
  static string[] Steps(string folder) { return Directory.Exists(folder) ? Directory.GetFiles(folder, "roomlerd-installer.log*") : new string[0]; }

  static int Hold(string file, string flag, string log, string steps, string how, string also, string theirs) {
    var read = new Dictionary<string, long>();
    foreach (var path in Steps(steps)) News(path, read);
    int before = Deletes(file);
    File.WriteAllText(flag, Now() + "waits, " + before + " deletes pending\r\n");
    var clock = Stopwatch.StartNew(); string why = how == "now" ? "at once" : null;
    while (why == null) {
      if (File.Exists(flag + ".stop") || clock.Elapsed.TotalSeconds > 280) { File.AppendAllText(flag, Now() + "never opened\r\n"); return 3; }
      foreach (var path in Steps(steps)) if (News(path, read).Contains("the wait is over")) why = "our own look is over";
      if (why == null && News(log, read).Contains("ActionStart(Name=RemoveFiles")) why = "the removal of the files begins";
      if (why == null) Thread.Sleep(0); // some 20 ms are all there is between that line and the delete
    }
    // Not while somebody has it open to write or to delete, our own look for one.
    FileStream open = null; int refused = 0;
    while (open == null) {
      try { open = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.Read); }
      catch (IOException e) {
        if (refused++ == 0) File.AppendAllText(flag, Now() + "refused: " + e.Message + "\r\n");
        if (File.Exists(flag + ".stop")) { File.AppendAllText(flag, Now() + "never opened\r\n"); return 3; }
      }
    }
    using (open) {
      File.AppendAllText(flag, Now() + "open: " + why + ", refused " + refused + " times before\r\n");
      while (!File.Exists(flag + ".stop") && (how != "moment" || Deletes(file) <= before)) Thread.Sleep(1);
      if (also != "") File.AppendAllText(flag, Now() + Also(also, theirs) + "\r\n");
    }
    File.AppendAllText(flag, Now() + "let go, " + Deletes(file) + " deletes pending\r\n");
    return 0;
  }
  static int Image(string file, string flag) {
    var start = new StartInfo(); start.cb = Marshal.SizeOf(typeof(StartInfo)); ProcessInfo made;
    if (!CreateProcessW(file, null, IntPtr.Zero, IntPtr.Zero, false, 4 | 0x08000000, IntPtr.Zero, null, ref start, out made)) { File.WriteAllText(flag, "error " + Marshal.GetLastWin32Error()); return 4; }
    File.WriteAllText(flag, Now() + "open: as process " + made.pid + "\r\n");
    while (!File.Exists(flag + ".stop")) Thread.Sleep(20);
    using (var p = Process.GetProcessById(made.pid)) { p.Kill(); p.WaitForExit(); }
    File.AppendAllText(flag, Now() + "let go\r\n");
    return 0;
  }
  static string Text(IntPtr window) { var text = new StringBuilder(2000); GetWindowTextW(window, text, 2000); return text.ToString(); }
  static int Person(string said, string flag) {
    File.WriteAllText(said, "");
    var known = new Dictionary<IntPtr, int>();
    File.WriteAllText(flag, "looks");
    while (!File.Exists(flag + ".stop")) {
      EnumWindows((window, context) => {
        var kind = new StringBuilder(200); GetClassNameW(window, kind, 200);
        if (!IsWindowVisible(window) || kind.ToString() != "#32770") return true;
        int pid; GetWindowThreadProcessId(window, out pid);
        try { using (var p = Process.GetProcessById(pid)) if (!p.ProcessName.Equals("msiexec", StringComparison.OrdinalIgnoreCase)) return true; } catch (ArgumentException) { return true; }
        var words = new List<string>(); var buttons = new Dictionary<string, IntPtr>();
        EnumChildWindows(window, (child, c) => {
          var type = new StringBuilder(200); GetClassNameW(child, type, 200); string text = Text(child);
          if (text != "") { if (type.ToString() == "Button") buttons[text.Replace("&", "")] = child; else words.Add(text); }
          return true;
        }, IntPtr.Zero);
        // The progress window has Cancel alone: no question.
        foreach (var answer in new[] { "No", "Ignore", "OK" }) {
          if (!buttons.ContainsKey(answer)) continue;
          int times; known.TryGetValue(window, out times);
          if (times == 0) File.AppendAllText(said, Now() + "[" + string.Join(", ", buttons.Keys) + "] " + string.Join(" ", words).Replace("\r", " ").Replace("\n", " ") + " -> " + answer + "\r\n");
          if (times % 40 == 0) PostMessageW(buttons[answer], 0xF5, IntPtr.Zero, IntPtr.Zero); // BM_CLICK, and again after 2 s
          known[window] = times + 1;
          break;
        }
        return true;
      }, IntPtr.Zero);
      Thread.Sleep(50);
    }
    return 0;
  }
  static int Main(string[] a) {
    if (a[0] == "hold") Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.High;
    if (a[0] == "hold") return Hold(a[1], a[2], a[3], a[4], a[5], a.Length > 6 ? a[6] : "", a.Length > 7 ? a[7] : "");
    if (a[0] == "image") return Image(a[1], a[2]);
    return Person(a[1], a[2]);
  }
}
'@ | Set-Content -LiteralPath "$helper.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$helper" "$helper.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
Add-Type -Namespace Smoke -Name AtBoot -MemberDefinition '[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern bool MoveFileExW(string from, string to, uint how);'

$steps = "$env:ProgramData\roomler\roomler\service-logs"
function Start-Helper([string]$label, [string]$flag, [string]$arguments) {
  $p = Start-Process -FilePath $helper -ArgumentList $arguments -PassThru
  $null = $p.Handle
  foreach ($i in 1..200) { if ((Test-Path -LiteralPath $flag) -or $p.HasExited) { break }; Start-Sleep -Milliseconds 50 }
  if (-not (Test-Path -LiteralPath $flag)) { throw "${label}: the helper did not start, so this cell proves nothing: $arguments" }
  [pscustomobject]@{ P = $p; Flag = $flag }
}
# Everything that waits for the boot, whosever it is.
function Get-AllPending {
  $sm = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
  foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) { "$($ops[$i]) -> $(if ($ops[$i + 1]) { $ops[$i + 1] } else { '(delete)' })" }
  }
}
# One run to its end. $hold: '', 'moment', 'end', 'now' or 'image'; $also: see the helper.
function Invoke-Asked([string]$label, [string]$arguments, [string]$hold = '', [string]$also = '') {
  $log = Join-Path $logDir "$label.log"
  $said = Join-Path $logDir "$label.asked.txt"
  $flag = Join-Path $env:RUNNER_TEMP "$label.hold"
  $before = [System.Collections.Generic.List[string]]@(Get-AllPending)
  $person = Start-Helper $label "$flag-person" "person `"$said`" `"$flag-person`""
  $holder = if ($hold -eq 'image') { Start-Helper $label $flag "image `"$exe`" `"$flag`"" }
            elseif ($hold) { Start-Helper $label $flag "hold `"$exe`" `"$flag`" `"$log`" `"$steps`" $hold $also" }
  $exit = 0
  try { Invoke-Installer -Label "msiexec, $label" -FilePath 'msiexec.exe' -Log $log -NoAnnotation -Tail 0 -Arguments "$arguments /l*v! `"$log`"" }
  catch {
    if ($_.Exception.Message -notmatch ' exited (\d+)\b') { throw }
    $exit = [int]$Matches[1]
  } finally {
    foreach ($h in @($holder, $person) | Where-Object { $_ }) {
      Set-Content -LiteralPath "$($h.Flag).stop" -Value 'stop'
      if (-not $h.P.WaitForExit(15000)) { $h.P.Kill() }
    }
  }
  if ($hold) { Get-Content -LiteralPath $flag | ForEach-Object { Write-Host "${label}: the other program: $_" } }
  $lines = @(Get-Content -LiteralPath $log)
  $new = @(foreach ($op in Get-AllPending) { if (-not $before.Remove($op)) { $op } })
  $r = [pscustomobject]@{
    Label = $label; Exit = $exit; New = $new
    Asked = @(Get-Content -LiteralPath $said)
    Left = [bool]($lines -match 'Info 1903\..*Deleting file .*\\Roomler\\roomlerd\.exe\.')
    Dropped = [bool]($lines -match 'roomler_msi_ca: (spare|older): dropped the delete of .*\\Roomler\\roomlerd\.exe from ')
    Aside = @($new | Where-Object { $_ -like '*\Config.Msi\*' })
    Step = @($lines -match 'roomler_msi_ca: restart:' | ForEach-Object { $_ -replace '^.*?roomler_msi_ca: ', '' })
  }
  Write-Host "${label}: exit $exit; asked: $(if ($r.Asked) { $r.Asked -join ' | ' } else { 'nothing' }); our step: $(if ($r.Step) { $r.Step -join ' | ' } else { 'not there' })"
  $new | ForEach-Object { Write-Host "${label}: came during the run: $_" }
  $r
}
$n = 0
# The next release, with or without the one step this is about.
function New-Next([switch]$Without) {
  $script:n++
  $script:version = "0.4.93$('{0:d2}' -f $script:n)"
  $path = New-Release $script:version "asked-$script:n.msi"
  if ($Without) { Edit-Msi $path @("UPDATE ``InstallExecuteSequence`` SET ``Condition``='0' WHERE ``Action``='DropNeedlessRestart'") }
  $path
}
# The case itself: the delete of roomlerd.exe was left to the boot and our step took it out
# again. A hold that came too late made no such run, and neither did one where a file that
# Windows Installer had moved aside waits as well: then a restart stays asked for, rightly.
# Those are made again, six times in all.
#   -First   runs before each try
#   -Also    what else comes about in that moment (the helper)
#   -Stays   something else keeps the restart asked for, and our step says that instead
#   -Leaves  how many new entries the run leaves for the boot, none of them for roomlerd.exe
$missed = 0
function Invoke-Moment([string]$label, [string]$ui, [switch]$Without, [switch]$Stays, [string]$Also = '', [int]$Leaves = 0, [scriptblock]$First = {}) {
  while ($true) {
    & $First | Out-Host
    $r = Invoke-Asked "$label$(if ($script:missed) { "-again-$script:missed" })" "/i `"$(New-Next -Without:$Without)`" $ui".Trim() 'moment' $Also
    if ($r.Left -and $r.Dropped -and -not $r.Aside) { break }
    $script:missed++
    Write-Host "::notice title=#5216, a cell made again::$($r.Label): left to the boot: $($r.Left); taken out again: $($r.Dropped); moved aside: $($r.Aside -join ', '); exit $($r.Exit)"
    if ($r.Aside -and ($r.Exit -ne 0) -and -not ($r.Step -match 'files? waits? for the next start')) { if (-not $Without -and -not $Stays) { Add-Wrong "$($r.Label): a file was moved aside, and our step does not say that it waits: $($r.Step -join ' | ')" } }
    if ($script:missed -gt 6) { throw "${label}: the case did not come about, so this cell proves nothing" }
  }
  Assert-Mode $r.Label $false $script:version
  if ((Get-ServiceFile $r.Label) -ne 'roomlerd.exe') { Add-Wrong "$($r.Label): the service does not run the file at the path" }
  if ((Get-AfterBoot) -ne 'the file at the path' -or $r.New.Count -ne $Leaves) { Add-Wrong "$($r.Label): after a file that was open for a moment $($r.New.Count) more entries wait for the boot, want ${Leaves}: $($r.New -join '; ')" }
  $r
}
$question = '\[(?=.*Yes)(?=.*No).*\] .*restart.* -> No$'
$gone = 'restart: no file waits for the next start: no restart is asked for'

$boot = (Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 60).LastBootUpTime
$bootKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
$second = 'PendingFileRenameOperations2'
$asFound = @{}
foreach ($name in 'PendingFileRenameOperations', $second) { $asFound[$name] = (Get-Item $bootKey).GetValue($name) }
function Restore-List([string]$name) {
  if ($null -ne $asFound[$name]) { Set-ItemProperty -LiteralPath $bootKey -Name $name -Value ([string[]]$asFound[$name]) -Type MultiString }
  else { Remove-ItemProperty -LiteralPath $bootKey -Name $name -ErrorAction SilentlyContinue }
}
Invoke-Msi '/i' (New-Next) (Join-Path $logDir 'asked-0-first.log') ''
Assert-Mode 'asked-0-first' $false $version
# A restart that another product waits for, pending all through: neither hidden nor claimed.
$theirs = Join-Path $env:RUNNER_TEMP 'another-product.tmp'
Set-Content -LiteralPath $theirs -Value 'theirs'
# PowerShell hands a plain $null over as an empty name.
if (-not [Smoke.AtBoot]::MoveFileExW($theirs, [NullString]::Value, 4)) { throw "the other product's delete could not be left to the boot: error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }

# 1. Nothing held: no question, as ever, though another product's restart is pending.
$r = Invoke-Asked 'asked-1-nothing-held' "/i `"$(New-Next)`""
if ($r.Exit -ne 0 -or $r.Asked -or ($r.Step -join ' | ') -ne 'restart: Windows Installer asks for no restart') { Add-Wrong "asked-1-nothing-held: exit $($r.Exit), asked $($r.Asked.Count), want 0, none and our step's line for it" }
Assert-Mode 'asked-1-nothing-held' $false $version

# 2. Open for a moment. Without the step a start with windows asks and a silent one ends
#    3010; with it neither. Every way of starting the package that a person or a tool has.
# Beside the first one runs the trace that the other job keeps for a case nobody made (its
# third question: who had the file open). Here the answer is known, so it is checked.
Start-FileTrace
try { $r = Invoke-Moment 'asked-2-without-windows' '' -Without }
finally { if ($traced) { & logman.exe stop 'NT Kernel Logger' -ets | Out-Null; $global:LASTEXITCODE = 0 } }
if ($traced) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $who = @(Get-WhoOpened $traceFile)
  Write-Host "the trace says who opened roomlerd.exe ($([int]$clock.Elapsed.TotalSeconds) s): $($who -join ', ')"
  if (-not ($who -like 'smoke-asked.exe (*')) { Add-Wrong 'the trace beside the run does not say that smoke-asked.exe opened roomlerd.exe' }
  Remove-Item -LiteralPath $traceFile -Force
}
if ($r.Exit -ne 3010 -or $r.Asked.Count -ne 1 -or $r.Asked[0] -notmatch $question) { throw "asked-2-without-windows: exit $($r.Exit), asked: $($r.Asked -join ' | '): without the step the question is not there, so the cells below prove nothing" }
$r = Invoke-Moment 'asked-2-without-silent' '/qn' -Without
if ($r.Exit -ne 3010) { throw "asked-2-without-silent: exit $($r.Exit), want 3010, or the cells below prove nothing" }
$i = 0
foreach ($ui in '', '/qb', '', '/qn', '/passive') {
  $i++
  $r = Invoke-Moment "asked-3-moment-$i" $ui
  if ($r.Exit -ne 0 -or $r.Asked) { Add-Wrong "$($r.Label) ($(if ($ui) { $ui } else { 'windows' })): exit $($r.Exit), asked: $($r.Asked -join ' | '); want 0 and no question" }
  if (($r.Step -join ' | ') -ne $gone) { Add-Wrong "$($r.Label): our step says '$($r.Step -join ' | ')', want '$gone'" }
}
# The same moment, and something else that keeps the restart asked for although no file of
# ours waits: the step sees it, says it, and leaves the note.
#   Another program leaves two files to the boot in those seconds, one in each list.
$came = Join-Path $env:RUNNER_TEMP 'came-meanwhile.tmp'
Set-Content -LiteralPath $came -Value 'theirs'
$r = Invoke-Moment 'asked-3-came' '/qn' -Stays -Also "came `"$came`"" -Leaves 2 -First { Restore-List $second }
if (@($r.New | Where-Object { $_ -like "*$came -> (delete)" -or $_ -like "*$came.2 -> (delete)" }).Count -ne 2) { throw "asked-3-came: the other program's two files were not left to the boot, so this cell proves nothing" }
$want = "restart: 2 files wait for the next start (2 of another program's): Windows asks, and a run without questions ends 3010"
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), our step says '$($r.Step -join ' | ')'; want 3010 and '$want'" }
#   The second list turns into something that is no list, which is the one entry Get-AllPending finds.
$r = Invoke-Moment 'asked-3-unread' '/qn' -Stays -Also 'unread' -Leaves 1 -First { Restore-List $second }
Restore-List $second
$want = "restart: ${second}: it is of type 1 | restart: what waits for the next start is not known: the restart stays asked for"
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), our step says '$($r.Step -join ' | ')'; want 3010 and '$want'" }
#   The command line wants a restart in any case (msiexec's /forcerestart). With windows alone:
#   there Windows Installer asks, and without them it restarts this runner by itself
#   (https://learn.microsoft.com/windows/win32/msi/reboot).
$r = Invoke-Moment 'asked-3-forced' 'REBOOT=Force' -Stays
$want = 'restart: the command line asks for a restart: it stays asked for'
if ($r.Exit -ne 3010 -or -not $r.Asked -or @($r.Asked -notmatch $question) -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), asked: $($r.Asked -join ' | '), our step says '$($r.Step -join ' | ')'; want 3010, the question and '$want'" }

# 3. Held to the end: the new file waits for the boot, and Windows says so in its own words.
function Invoke-Held([string]$name, [string]$ui) {
  do {
    $label = "$name$(if ($script:missed) { "-again-$script:missed" })"
    $r = Invoke-Asked $label "/i `"$(New-Next)`" $ui".Trim() 'end'
    Assert-Mode $label $false $script:version
    $own = @($r.New | Where-Object { $_ -like "* -> *$exe" } | ForEach-Object { Split-Path -Leaf (($_ -split ' -> ')[0]) })
  } while (-not ($r.Left -and $own.Count -eq 1) -and ++$script:missed -le 6)
  $boots = Get-AfterBoot
  Write-Host "${label}: the boot would leave $boots; this install's own copy: $($own -join ', ')"
  if (-not $r.Left -or $own.Count -ne 1) { throw "${label}: the file was not held to the end, so this cell proves nothing" }
  if ($boots -ne $own[0]) { Add-Wrong "${label}: the boot would leave $boots, want this install's own copy" }
  if ($r.Exit -ne 3010) { Add-Wrong "${label}: exit $($r.Exit), want 3010" }
  if ($ui -ne '/qn' -and ($r.Asked.Count -ne 1 -or $r.Asked[0] -notmatch $question)) { Add-Wrong "${label}: a restart is needed, and the person is asked: $($r.Asked -join ' | ')" }
  if (($r.Step -join ' | ') -notmatch '^restart: \d+ files? waits? for the next start \(.*roomlerd\.exe') { Add-Wrong "${label}: our step does not say what waits: $($r.Step -join ' | ')" }
}
Invoke-Held 'asked-4-held-1' ''
Invoke-Held 'asked-4-held-2' '/qb'
# And the next update clears that, without a question, also where it meets the moment of 2
# itself. The delete of the held one's copy comes in its run and waits for the boot, and is
# the one new entry that needs no restart: nothing ever ran from that copy.
$r = Invoke-Moment 'asked-5-next' '' -Leaves 1 -First { Invoke-Held 'asked-4-held-3' '/qn' }
if ("$($r.New)" -notlike '*\Roomler\TBM*.tmp -> (delete)') { throw "$($r.Label): the held one's copy is not the one entry that came, so this cell proves nothing: $($r.New -join '; ')" }
if ($r.Exit -ne 0 -or $r.Asked -or ($r.Step -join ' | ') -ne $gone) { Add-Wrong "$($r.Label): exit $($r.Exit), asked $($r.Asked.Count), our step says '$($r.Step -join ' | ')'; want 0, no question and '$gone'" }
$installed = Join-Path $out "asked-$n.msi"

# 4. A program still runs from the old file as a repair replaces it. Windows Installer moves
#    that file aside and leaves it to the boot: the one restart that is right although no
#    file of ours waits at its path. It stays asked for.
$r = Invoke-Asked 'asked-6-still-runs' "/fa `"$installed`" /qn" 'image'
Assert-Mode 'asked-6-still-runs' $false $version
if (-not $r.Aside) { throw 'asked-6-still-runs: no file was moved aside, so this cell proves nothing' }
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -notmatch '^restart: \d+ files? waits? for the next start \(.*\.rbf') { Add-Wrong "asked-6-still-runs: exit $($r.Exit), our step: $($r.Step -join ' | '); want 3010 and the file that waits" }

# 5. An uninstall is as it was: its files wait for the boot because they are to go.
$r = Invoke-Asked 'asked-7-uninstall-held' "/x `"$installed`" /qb" 'now'
if ($r.Exit -ne 3010 -or $r.Asked.Count -ne 1 -or $r.Step) { Add-Wrong "asked-7-uninstall-held: exit $($r.Exit), asked: $($r.Asked -join ' | '), our step: $($r.Step -join ' | '); want 3010, the question, and no step" }
if (Get-Service Roomler -ErrorAction SilentlyContinue) { throw 'asked-7-uninstall-held: the service is still there' }

if (-not @(Get-AllPending | Where-Object { $_ -like "*$theirs -> (delete)" })) { Add-Wrong "the other product's delete no longer waits for the boot" }
if ((Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 60).LastBootUpTime -ne $boot) { Add-Wrong 'Windows was restarted' }
if ($wrong) { throw "#5216: $($wrong -join ' | ')" }
# The next step finds the lists as this one did.
foreach ($name in @($asFound.Keys)) { Restore-List $name }
Write-Host "OK: a restart is asked for where a file waits for it, and nowhere else ($missed cells made again)"
