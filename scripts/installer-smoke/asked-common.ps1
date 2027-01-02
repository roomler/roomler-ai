# #5216, #5494 - who asks for a restart, and who is in the way: the helper and the one run
# that the cells of the per-Machine package (restart-question.ps1) and of the per-User one
# (restart-question-user.ps1) share. For dot-sourcing, after installer-run.ps1 and after
# $exe (the installed roomlerd.exe), $logDir and $steps (our steps' logs) are set.

# Somebody else's program, and the person at the screen. A program with no window and no
# console, or Windows Installer would ask about it as a program that has to be closed.
#   hold <file> <flag> <msi log> <our steps' logs> moment|end|before|now   opens the file to
#          read it, sharing read only: as our own look at who has it open is over, right before
#          the old product's removal deletes it (before, now: at once). Until that delete is
#          left to the boot (moment, before), or to the end (end, now). Two more words say what
#          else comes about in that moment:
#          came <file>  another program leaves its file to the boot, and one more, <file>.2,
#                       in the second list
#          unread       the second list is no list any more
#   image <file> <flag>     the file as a running program: suspended, so it never runs a line
#   person <out> <flag> [<program>]   writes down every question of Windows Installer's, and
#          says No. They come from msiexec, or from the program that runs it in itself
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
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageTimeoutW(IntPtr window, uint message, IntPtr w, StringBuilder l, uint flags, uint ms, out IntPtr answer);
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
    var clock = Stopwatch.StartNew(); string why = how == "now" || how == "before" ? "at once" : null;
    bool toTheEnd = how == "end" || how == "now";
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
      while (!File.Exists(flag + ".stop") && (toTheEnd || Deletes(file) <= before)) Thread.Sleep(1);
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
  // The lines of a list box: the programs that Windows wants closed stand in one.
  static string Lines(IntPtr list) {
    var lines = new List<string>(); IntPtr n, length;
    if (SendMessageTimeoutW(list, 0x18B, IntPtr.Zero, null, 2, 2000, out n) == IntPtr.Zero) return "{}"; // LB_GETCOUNT
    for (int i = 0; i < (int)n && i < 50; i++) {
      var line = new StringBuilder(1000);
      if (SendMessageTimeoutW(list, 0x18A, (IntPtr)i, null, 2, 2000, out length) == IntPtr.Zero || (int)length < 0 || (int)length >= 1000) continue; // LB_GETTEXTLEN
      if (SendMessageTimeoutW(list, 0x189, (IntPtr)i, line, 2, 2000, out length) != IntPtr.Zero) lines.Add(line.ToString()); // LB_GETTEXT
    }
    return "{" + string.Join(", ", lines) + "}";
  }
  static int Person(string said, string flag, string program) {
    File.WriteAllText(said, "");
    var known = new Dictionary<IntPtr, int>(); var early = new Dictionary<IntPtr, int>();
    File.WriteAllText(flag, "looks");
    while (!File.Exists(flag + ".stop")) {
      EnumWindows((window, context) => {
        var kind = new StringBuilder(200); GetClassNameW(window, kind, 200);
        if (!IsWindowVisible(window) || kind.ToString() != "#32770") return true;
        int pid; GetWindowThreadProcessId(window, out pid);
        try { using (var p = Process.GetProcessById(pid)) if (!p.ProcessName.Equals(program, StringComparison.OrdinalIgnoreCase)) return true; } catch (ArgumentException) { return true; }
        var words = new List<string>(); var buttons = new Dictionary<string, IntPtr>();
        EnumChildWindows(window, (child, c) => {
          var type = new StringBuilder(200); GetClassNameW(child, type, 200); string text = type.ToString() == "ListBox" ? Lines(child) : Text(child);
          if (text != "") { if (type.ToString() == "Button") buttons[text.Replace("&", "")] = child; else words.Add(text); }
          return true;
        }, IntPtr.Zero);
        // A list that is not filled yet: once more, for 1 s at most.
        int looks; early.TryGetValue(window, out looks); early[window] = looks + 1;
        if (words.Contains("{}") && looks < 20) return true;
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
    return Person(a[1], a[2], a.Length > 3 ? a[3] : "msiexec");
  }
}
'@ | Set-Content -LiteralPath "$helper.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$helper" "$helper.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }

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
# One run to its end. $hold: '', 'moment', 'end', 'before', 'now' or 'image'; $also: see the helper.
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
$question = '\[(?=.*Yes)(?=.*No).*\] .*restart.* -> No$'
$gone = 'restart: no file waits for the next start: no restart is asked for'
