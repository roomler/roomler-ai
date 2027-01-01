// lab.exe (#3473, throwaway): "service <name>" is a made-up service, "trigger <service> <provider> [type:hex]..." gives one a custom start trigger,
// "still <id>" and "on <id>" hold a program and let it go on, as a busy computer does.
using System; using System.ComponentModel; using System.IO; using System.Runtime.InteropServices; using System.ServiceProcess; using System.Threading;
unsafe class Lab : ServiceBase {
  const string Dir = @"C:\lab3473\";
  static void Log(string n, string s) { for (int i = 0; i < 50; i++) try { File.AppendAllText(Dir + n + ".log", DateTime.UtcNow.ToString("o") + "\t" + s + "\n"); return; } catch (IOException) { Thread.Sleep(5); } }
  static int Last() { return new Win32Exception().NativeErrorCode; }
  [DllImport("advapi32.dll", SetLastError = true)] static extern int QueryServiceDynamicInformation(IntPtr status, uint level, uint** info);
  Lab(string n) { ServiceName = n; }
  protected override void OnStart(string[] a) { uint* p = null; string why = QueryServiceDynamicInformation(ServiceHandle, 1, &p) != 0 ? (*p).ToString() : "error " + Last(); Log(ServiceName, "RUNNING reason " + why + " args [" + string.Join("|", a) + "]"); }
  protected override void OnStop() { Log(ServiceName, "STOPPED"); }
  struct Item { public uint Type, Size; public byte* Data; }
  struct Trigger { public uint Type, Action; public Guid* Provider; public uint Count; public Item* Items; }
  struct Info { public uint Count; public Trigger* Triggers; public byte* Reserved; }
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenSCManagerW(string m, string d, uint access);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenServiceW(IntPtr m, string n, uint access);
  [DllImport("advapi32.dll", SetLastError = true)] static extern int ChangeServiceConfig2W(IntPtr s, uint level, Info* i);
  [DllImport("ntdll.dll")] static extern int NtSuspendProcess(IntPtr p);
  [DllImport("ntdll.dll")] static extern int NtResumeProcess(IntPtr p);
  static int Main(string[] a) {
    if (a[0] == "still" || a[0] == "on") { IntPtr h = System.Diagnostics.Process.GetProcessById(int.Parse(a[1])).Handle; Console.WriteLine(a[0] + " " + a[1] + ": " + (a[0] == "still" ? NtSuspendProcess(h) : NtResumeProcess(h))); return 0; }
    if (a[0] == "service") { string mode = File.ReadAllText(Dir + a[1] + ".mode").Trim(); Log(a[1], "BORN " + mode); if (mode == "never") Thread.Sleep(600000); else Run(new Lab(a[1])); return 0; }
    // SERVICE_TRIGGER_TYPE_CUSTOM 20, SERVICE_TRIGGER_ACTION_SERVICE_START 1, SERVICE_CONFIG_TRIGGER_INFO 8: winsvc.h of the SDK 10.0.26100
    int n = a.Length - 3; Item* items = stackalloc Item[Math.Max(1, n)]; byte* room = stackalloc byte[8192];
    for (int i = 0; i < n; i++) { string[] q = a[i + 3].Split(':'); items[i].Type = uint.Parse(q[0]); items[i].Size = (uint)q[1].Length / 2; items[i].Data = room; for (int k = 0; k < q[1].Length / 2; k++) *room++ = Convert.ToByte(q[1].Substring(2 * k, 2), 16); }
    Guid g = new Guid(a[2]); Trigger t = new Trigger { Type = 20, Action = 1, Provider = &g, Count = (uint)n, Items = n == 0 ? null : items }; Info f = new Info { Count = 1, Triggers = &t };
    IntPtr s = OpenServiceW(OpenSCManagerW(null, null, 1), a[1], 2 | 16); bool ok = s != IntPtr.Zero && ChangeServiceConfig2W(s, 8, &f) != 0; int e = Last(); Console.WriteLine("trigger of " + a[1] + ", " + n + " items: " + (ok ? "set" : "error " + e)); return ok ? 0 : 1; }
}
