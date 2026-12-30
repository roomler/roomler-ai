// Throwaway (#5494). One small program with four jobs, built by Windows' own csc.exe:
//   hold    a program that opens a file to read it and shares reading only, for a moment
//           that begins with a line of the installer's log: a plain open and a plain close
//   person  the person at the screen: writes down every question of Windows Installer's
//           and answers it
//   limited starts a program with the rights of a person who is no administrator
//   read    reads tracerpt's CSV of Windows' kernel trace: who opened roomlerd.exe, when,
//           what the opener lets others do meanwhile, how long, and every refused opening
using System; using System.Collections.Generic; using System.ComponentModel; using System.Diagnostics; using System.Globalization; using System.IO; using System.Linq; using System.Runtime.InteropServices; using System.Text; using System.Threading;
[assembly: System.Reflection.AssemblyTitle("lab-holder")]
static class P {
  delegate bool Each(IntPtr window, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr window, Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr window, StringBuilder text, int size);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr w, IntPtr l);
  [DllImport("kernel32.dll")] static extern void GetSystemTimePreciseAsFileTime(out long time);
  static string At(long t) { return DateTime.FromFileTimeUtc(t).ToString("HH:mm:ss.ffffff", CultureInfo.InvariantCulture); }
  static string Now() { long t; GetSystemTimePreciseAsFileTime(out t); return At(t) + " "; }

  // ---- hold
  const string BootKey = @"SYSTEM\CurrentControlSet\Control\Session Manager";
  static int Deletes(string file) {
    int n = 0;
    using (var key = Microsoft.Win32.Registry.LocalMachine.OpenSubKey(BootKey))
      foreach (var name in new[] { "PendingFileRenameOperations", "PendingFileRenameOperations2" }) {
        var ops = key.GetValue(name) as string[]; if (ops == null) continue;
        for (int i = 0; i + 1 < ops.Length; i += 2) if (ops[i + 1] == "" && ops[i].EndsWith(file, StringComparison.OrdinalIgnoreCase)) n++;
      }
    return n;
  }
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
  // how: "moment" until the delete is left to the next start, "end" until told, or a number of ms
  static int Hold(string file, string flag, string log, string steps, string how) {
    Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.High;
    var read = new Dictionary<string, long>();
    foreach (var path in Steps(steps)) News(path, read);
    int before = Deletes(file); int ms; bool timed = int.TryParse(how, out ms);
    File.WriteAllText(flag, Now() + "waits, " + before + " deletes pending\r\n");
    var clock = Stopwatch.StartNew(); string why = null;
    while (why == null) {
      if (File.Exists(flag + ".stop") || clock.Elapsed.TotalSeconds > 280) { File.AppendAllText(flag, Now() + "never opened\r\n"); return 3; }
      foreach (var path in Steps(steps)) if (News(path, read).Contains("the wait is over")) why = "our own look is over";
      // Without a log to read (the updater's own log is written late): a file that Windows
      // Installer takes away half a second before roomlerd.exe.
      if (log.StartsWith("gone:")) { if (!File.Exists(log.Substring(5))) why = "the old Start menu entry is gone"; }
      else if (why == null && News(log, read).Contains("ActionStart(Name=RemoveFiles")) why = "the removal of the files begins";
      if (why == null) Thread.Sleep(0);
    }
    FileStream open = null; int refused = 0;
    while (open == null) {
      try { open = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.Read); }
      catch (IOException e) {
        if (refused++ == 0) File.AppendAllText(flag, Now() + "refused: " + e.Message + "\r\n");
        if (File.Exists(flag + ".stop") || clock.Elapsed.TotalSeconds > 280) { File.AppendAllText(flag, Now() + "never opened\r\n"); return 3; }
      }
    }
    var held = Stopwatch.StartNew(); string opened = Now();
    using (open) {
      if (timed) { while (held.Elapsed.TotalMilliseconds < ms) Thread.SpinWait(200); }
      else while (!File.Exists(flag + ".stop") && (how != "moment" || Deletes(file) <= before)) Thread.Sleep(1);
    }
    string gone = Now(); double took = held.Elapsed.TotalMilliseconds;
    File.AppendAllText(flag, opened + "open: " + why + ", refused " + refused + " times before\r\n" + gone + "let go after " + took.ToString("0.0", CultureInfo.InvariantCulture) + " ms, " + Deletes(file) + " deletes pending\r\n");
    return 0;
  }

  // ---- person
  static string Text(IntPtr window) { var text = new StringBuilder(2000); GetWindowTextW(window, text, 2000); return text.ToString(); }
  static int Person(string said, string flag) {
    int retries = 0;
    File.WriteAllText(said, "");
    var known = new Dictionary<IntPtr, int>(); var last = new Dictionary<IntPtr, string>();
    File.WriteAllText(flag, "looks");
    while (!File.Exists(flag + ".stop")) {
      // A window that went away: its number may come again for another question.
      foreach (var gone in new List<IntPtr>(known.Keys)) if (!IsWindowVisible(gone)) { known.Remove(gone); last.Remove(gone); }
      EnumWindows((window, context) => {
        var kind = new StringBuilder(200); GetClassNameW(window, kind, 200);
        if (!IsWindowVisible(window)) return true;
        int pid; GetWindowThreadProcessId(window, out pid);
        try { using (var p = Process.GetProcessById(pid)) if (!p.ProcessName.Equals("msiexec", StringComparison.OrdinalIgnoreCase)) return true; } catch (ArgumentException) { return true; }
        var words = new List<string>(); var buttons = new Dictionary<string, IntPtr>();
        EnumChildWindows(window, (child, c) => {
          if (!IsWindowVisible(child)) return true;
          var type = new StringBuilder(200); GetClassNameW(child, type, 200); string text = Text(child);
          if (text != "") { if (type.ToString() == "Button") buttons[text.Replace("&", "")] = child; else words.Add(text); }
          return true;
        }, IntPtr.Zero);
        // The progress window has Cancel alone: no question.
        if (buttons.Count == 0 || (buttons.Count == 1 && buttons.ContainsKey("Cancel"))) return true;
        string all = "[" + string.Join(", ", buttons.Keys) + "] " + string.Join(" ", words).Replace("\r", " ").Replace("\n", " ");
        // A person tries again three times, then gives up, and means it.
        var order = new[] { "No", "Ignore", "OK", "Cancel", "Close" };
        if (all.Contains("sure you want to cancel")) order = new[] { "Yes" };
        else if (buttons.ContainsKey("Retry") && !known.ContainsKey(window) && retries < 3) { retries++; Thread.Sleep(2000); order = new[] { "Retry" }; }
        else if (buttons.ContainsKey("Retry") && known.ContainsKey(window)) order = new[] { last[window].EndsWith("|r") ? "Retry" : "Cancel" };
        foreach (var answer in order) {
          if (!buttons.ContainsKey(answer)) continue;
          int times; known.TryGetValue(window, out times); string was; last.TryGetValue(window, out was);
          string mark = all + (answer == "Retry" ? "|r" : ""); if (times == 0 || was != mark) { times = 0; last[window] = mark; File.AppendAllText(said, Now() + all + " -> " + answer + "\r\n"); }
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

  // ---- limited
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct StartInfo { public int cb; public string a, desktop, c; public int d, e, f, g, h, i, j, k; public short l, m; public IntPtr n, o, p, q; }
  [StructLayout(LayoutKind.Sequential)] struct ProcessInfo { public IntPtr process, thread; public int pid, tid; }
  [StructLayout(LayoutKind.Sequential)] struct Label { public IntPtr sid; public int attributes; }
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SaferCreateLevel(int scope, int level, int open, out IntPtr handle, IntPtr reserved);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SaferComputeTokenFromLevel(IntPtr level, IntPtr from, out IntPtr to, int flags, IntPtr reserved);
  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool ConvertStringSidToSidW(string text, out IntPtr sid);
  [DllImport("advapi32.dll")] static extern int GetLengthSid(IntPtr sid);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SetTokenInformation(IntPtr token, int what, ref Label label, int size);
  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool CreateProcessAsUserW(IntPtr token, string app, StringBuilder line, IntPtr a, IntPtr b, bool inherit, uint flags, IntPtr env, string dir, ref StartInfo start, out ProcessInfo made);
  [DllImport("kernel32.dll", SetLastError = true)] static extern uint WaitForSingleObject(IntPtr handle, uint ms);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out int code);
  static int Limited(string wait, string line) {
    IntPtr level, token, medium;
    if (!SaferCreateLevel(2, 0x20000, 1, out level, IntPtr.Zero)) throw new Win32Exception();           // user scope, a normal user
    if (!SaferComputeTokenFromLevel(level, IntPtr.Zero, out token, 0, IntPtr.Zero)) throw new Win32Exception();
    if (!ConvertStringSidToSidW("S-1-16-8192", out medium)) throw new Win32Exception();
    var label = new Label { sid = medium, attributes = 0x20 };
    if (!SetTokenInformation(token, 25, ref label, Marshal.SizeOf(typeof(Label)) + GetLengthSid(medium))) throw new Win32Exception();
    var start = new StartInfo(); start.cb = Marshal.SizeOf(typeof(StartInfo)); ProcessInfo made;
    if (!CreateProcessAsUserW(token, null, new StringBuilder(line), IntPtr.Zero, IntPtr.Zero, false, 0, IntPtr.Zero, null, ref start, out made)) throw new Win32Exception();
    if (wait == "0") return 0;
    if (WaitForSingleObject(made.process, uint.Parse(wait) * 1000) != 0) return 258;
    int code; GetExitCodeProcess(made.process, out code); return code;
  }

  // ---- read: <csv> <names> <out> <part of the path>
  class Open { public long at, cleanup, close; public int pid; public string who, name; public uint share, options, status; public bool ended; }
  static List<string> Split(string line) {
    var r = new List<string>(40); int i = 0;
    while (i <= line.Length) {
      while (i < line.Length && line[i] == ' ') i++;
      if (i < line.Length && line[i] == '"') { int e = line.IndexOf('"', i + 1); if (e < 0) e = line.Length; r.Add(line.Substring(i + 1, Math.Max(0, e - i - 1))); int k = line.IndexOf(',', Math.Min(e, line.Length)); if (k < 0) break; i = k + 1; }
      else { int k = line.IndexOf(',', i); if (k < 0) { r.Add(line.Substring(i).Trim()); break; } r.Add(line.Substring(i, k - i).Trim()); i = k + 1; }
    }
    return r;
  }
  static long Num(string s) { s = s.Trim(); if (s.StartsWith("0x", StringComparison.OrdinalIgnoreCase)) { ulong u; return ulong.TryParse(s.Substring(2), NumberStyles.HexNumber, CultureInfo.InvariantCulture, out u) ? unchecked((long)u) : 0; } long v; return long.TryParse(s, out v) ? v : 0; }
  static string Share(uint s) { return ((s & 1) != 0 ? "R" : "-") + ((s & 2) != 0 ? "W" : "-") + ((s & 4) != 0 ? "D" : "-"); }
  static int Read(string csv, string namesFile, string outFile, string part) {
    var names = new Dictionary<int, string>(); var services = new Dictionary<int, string>();
    if (File.Exists(namesFile)) foreach (var l in File.ReadAllLines(namesFile)) { var c = l.Split('\t'); int id; if (c.Length > 1 && int.TryParse(c[0], out id)) { names[id] = c[1]; if (c.Length > 2) services[id] = c[2]; } }
    var pending = new Dictionary<string, Open>(); var live = new Dictionary<string, Open>(); var all = new List<Open>(); var notes = new List<KeyValuePair<long, string>>();
    long first = 0, last = 0, lines = 0, files = 0; var kinds = new Dictionary<string, int>();
    foreach (var line in File.ReadLines(csv)) {
      int i = 0; while (i < line.Length && line[i] == ' ') i++;
      bool io = string.CompareOrdinal(line, i, "FileIo", 0, 6) == 0, pr = !io && string.CompareOrdinal(line, i, "Process,", 0, 8) == 0;
      if (!io && !pr) continue;
      lines++;
      var c = Split(line); if (c.Count < 20) continue; while (c.Count < 27) c.Add("");
      string k = c[1]; long t = Num(c[16]); if (t == 0) continue; int pid = (int)Num(c[9]);
      if (first == 0) first = t; if (t > last) last = t;
      if (pr) {
        // UniqueProcessKey, ProcessId, ParentId, SessionId, ExitStatus, DirectoryTableBase, Flags, UserSID, ImageFileName, CommandLine
        int id = (int)Num(c[20]); string image = c.Skip(21).FirstOrDefault(x => x.EndsWith(".exe", StringComparison.OrdinalIgnoreCase));
        if (image != null) {
          names[id] = image;
          if (k == "Start") { services.Remove(id); if (image.StartsWith("roomler", StringComparison.OrdinalIgnoreCase) || image.StartsWith("msiexec", StringComparison.OrdinalIgnoreCase)) notes.Add(new KeyValuePair<long, string>(t, "starts: " + image + " (" + id + ")")); }
          if (k == "End" && (image.StartsWith("roomler", StringComparison.OrdinalIgnoreCase) || image.StartsWith("msiexec", StringComparison.OrdinalIgnoreCase))) notes.Add(new KeyValuePair<long, string>(t, "ends: " + image + " (" + id + ")"));
        }
        continue;
      }
      files++; int n; kinds.TryGetValue(k, out n); kinds[k] = n + 1;
      if (k == "Create") {
        live.Remove(c[20]);
        string path = c[25];
        bool ours = path.EndsWith(part, StringComparison.OrdinalIgnoreCase);
        if (ours) {
          string who; if (!names.TryGetValue(pid, out who)) who = "?";
          string s; if (services.TryGetValue(pid, out s) && s != "") who += " [" + s + "]";
          var o = new Open { at = t, pid = pid, who = who, name = path.Substring(path.LastIndexOf('\\') + 1), options = (uint)Num(c[22]), share = (uint)Num(c[24]) };
          all.Add(o); pending[c[19]] = o; live[c[20]] = o;
        } else pending.Remove(c[19]);
      } else if (k == "OperationEnd") {
        Open o; if (pending.TryGetValue(c[19], out o)) { o.status = (uint)Num(c[21]); o.ended = true; pending.Remove(c[19]); if (o.status >= 0x80000000) foreach (var x in live.Where(x => x.Value == o).Select(x => x.Key).ToList()) live.Remove(x); }
      } else if (k == "Cleanup") { Open o; if (live.TryGetValue(c[20], out o) && o.cleanup == 0) o.cleanup = t; }
      else if (k == "Close") { Open o; if (live.TryGetValue(c[20], out o)) { o.close = t; if (o.cleanup == 0) o.cleanup = t; live.Remove(c[20]); } }
      else if (k.StartsWith("Rename") || k.StartsWith("Delete") || k.StartsWith("Dlete")) {
        Open o; string who; if (!names.TryGetValue(pid, out who)) who = "?";
        if (live.TryGetValue(c[20], out o)) notes.Add(new KeyValuePair<long, string>(t, k + " of " + o.name + " by " + who + " (" + pid + ")"));
      }
    }
    // A process that lived before the trace has its name only at the end of the trace.
    foreach (var o in all) if (o.who == "?") { string who; if (names.TryGetValue(o.pid, out who)) o.who = who; }
    long stop = last; var rows = new List<KeyValuePair<long, string>>(notes);
    Func<Open, string> held = o => o.cleanup == 0 ? "never let go in the trace" : ((o.cleanup - o.at) / 10000.0).ToString("0.000", CultureInfo.InvariantCulture) + " ms";
    foreach (var o in all) rows.Add(new KeyValuePair<long, string>(o.at, o.who + " (" + o.pid + ") opens " + o.name + " share=" + Share(o.share) + " options=0x" + o.options.ToString("x") + " status=0x" + o.status.ToString("x") + (o.status >= 0x80000000 ? "" : " held " + held(o))));
    using (var w = new StreamWriter(outFile)) {
      w.WriteLine("SEEN lines=" + lines + " file-events=" + files + " first=" + At(first) + " last=" + At(last) + " opens-of-the-file=" + all.Count + " kinds=" + string.Join(",", kinds.OrderByDescending(x => x.Value).Take(12).Select(x => x.Key + ":" + x.Value)));
      foreach (var r in rows.OrderBy(x => x.Key)) w.WriteLine("ROW " + At(r.Key) + " " + r.Value);
      foreach (var g in all.Where(o => o.status < 0x80000000).GroupBy(o => o.who + " share=" + Share(o.share)).OrderByDescending(g => g.Count()))
        w.WriteLine("SUM " + g.Key + " times=" + g.Count() + " longest=" + (g.Max(o => (o.cleanup == 0 ? stop : o.cleanup) - o.at) / 10000.0).ToString("0.000", CultureInfo.InvariantCulture) + " ms");
      // Every refused opening (sharing violation), and who had the file open right then.
      foreach (var v in all.Where(o => o.status == 0xC0000043)) {
        w.WriteLine("REFUSED " + At(v.at) + " " + v.who + " (" + v.pid + ") share=" + Share(v.share) + " options=0x" + v.options.ToString("x"));
        foreach (var o in all.Where(o => o != v && o.status < 0x80000000 && o.at <= v.at && (o.cleanup == 0 || o.cleanup >= v.at)))
          w.WriteLine("REFUSED-BESIDE " + At(v.at) + " open then: " + o.who + " (" + o.pid + ") since " + At(o.at) + " share=" + Share(o.share) + " held " + held(o));
      }
      // Whoever does not let others delete it, but Windows Installer itself.
      foreach (var o in all.Where(o => o.status < 0x80000000 && (o.share & 4) == 0)) w.WriteLine("NODELETE " + At(o.at) + " " + o.who + " (" + o.pid + ") share=" + Share(o.share) + " held " + held(o));
    }
    return 0;
  }
  static int Main(string[] a) {
    switch (a[0]) {
      case "hold": return Hold(a[1], a[2], a[3], a[4], a[5]);
      case "person": return Person(a[1], a[2]);
      case "limited": return Limited(a[1], a[2]);
      case "live": Thread.Sleep(int.Parse(a[1])); return 0;
      default: try { return Read(a[1], a[2], a[3], a[4]); } catch (Exception e) { File.WriteAllText(a[3], "FAULT " + e); return 9; }
    }
  }
}
