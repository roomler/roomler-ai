# One script of cells as a program of its own, with a limit. A step that stood for its whole
# limit ended with the runner's "timed out" and told nobody why (#5494): this one saves what
# was on the screen and who ran, twice, 20 s apart, then ends the script and fails.
# What comes behind its own two parameters goes to the script as it is.
# In msi-logs\stands-<script>, which the job uploads when it fails: every window with its
# text, every process with its parent and session, a picture, and our own logs. The
# installer's logs are beside it.
param([Parameter(Mandatory)][string]$Cells, [int]$Seconds = 420, [Parameter(ValueFromRemainingArguments)][string[]]$With)
$ErrorActionPreference = 'Stop'
$p = Start-Process pwsh -ArgumentList (@('-NoProfile', '-NonInteractive', '-File', $Cells) + @($With | Where-Object { $_ }) | ForEach-Object { if ($_ -match '\s') { "`"$_`"" } else { $_ } }) -NoNewWindow -PassThru
$null = $p.Handle
if ($p.WaitForExit($Seconds * 1000)) { exit $p.ExitCode }

$ErrorActionPreference = 'Continue'
$name = [IO.Path]::GetFileNameWithoutExtension($Cells)
Write-Host "::error title=$name stands still::it is not over after $Seconds s. What was there is in msi-logs\stands-$name"
$to = Join-Path $env:RUNNER_TEMP "msi-logs\stands-$name"
New-Item -ItemType Directory -Path $to -Force | Out-Null
Add-Type @'
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Text;
public static class Seen {
  delegate bool Each(IntPtr window, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr window, Each each, IntPtr context);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr window, StringBuilder text, int size);
  static string Text(IntPtr window) {
    var text = new StringBuilder(900); GetWindowTextW(window, text, 900);
    var kind = new StringBuilder(200); GetClassNameW(window, kind, 200);
    return "[" + kind + "] " + text;
  }
  public static string[] Windows() {
    var all = new List<string>();
    EnumWindows((window, context) => {
      if (!IsWindowVisible(window)) return true;
      int pid; GetWindowThreadProcessId(window, out pid);
      all.Add(pid + " " + Text(window));
      EnumChildWindows(window, (child, c) => { string text = Text(child); if (!text.EndsWith("] ")) all.Add("      " + text); return true; }, IntPtr.Zero);
      return true;
    }, IntPtr.Zero);
    return all.ToArray();
  }
}
'@
foreach ($look in 1, 2) {
  [Seen]::Windows() | Set-Content (Join-Path $to "windows-$look.txt")
  Get-CimInstance Win32_Process -OperationTimeoutSec 60 | Sort-Object CreationDate |
    ForEach-Object { '{0:HH:mm:ss} {1} <- {2} session {3} {4} cpu {5} s | {6}' -f $_.CreationDate, $_.ProcessId, $_.ParentProcessId, $_.SessionId, $_.Name, [int](($_.KernelModeTime + $_.UserModeTime) / 10000000), $_.CommandLine } |
    Set-Content (Join-Path $to "processes-$look.txt")
  if ($look -eq 1) { Start-Sleep -Seconds 20 }
}
try {
  Add-Type -AssemblyName System.Windows.Forms, System.Drawing
  $screen = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $picture = [System.Drawing.Bitmap]::new($screen.Width, $screen.Height)
  [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen($screen.Location, [System.Drawing.Point]::Empty, $screen.Size)
  $picture.Save((Join-Path $to 'screen.png'))
} catch { Write-Host "no picture of the screen: $($_.Exception.Message)" }
foreach ($root in "$env:LOCALAPPDATA\roomler", "$env:ProgramData\roomler", 'C:\Users\*\AppData\Local\roomler') {
  Get-ChildItem $root -Recurse -File -Filter '*.log*' -ErrorAction SilentlyContinue | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $to ($_.FullName -replace '[:\\]', '_')) -ErrorAction SilentlyContinue }
}
# What the accounts of a script's own wrote, installer logs among it.
foreach ($theirs in Get-Item "$env:SystemDrive\smoke-*\logs" -ErrorAction SilentlyContinue) { Copy-Item -LiteralPath $theirs.FullName -Destination (Join-Path $to $theirs.Parent.Name) -Recurse -ErrorAction SilentlyContinue }
Write-Host '--- windows:'
Get-Content (Join-Path $to 'windows-2.txt') | Select-Object -First 40 | ForEach-Object { Write-Host "    $_" }
Write-Host '--- the installer and our programs:'
Select-String -Path (Join-Path $to 'processes-2.txt') -Pattern 'msiexec|roomler|smoke-' | Select-Object -First 30 | ForEach-Object { Write-Host "    $($_.Line.Substring(0, [Math]::Min(260, $_.Line.Length)))" }
$newest = Get-ChildItem (Join-Path $env:RUNNER_TEMP 'msi-logs') -Filter '*.log' | Sort-Object LastWriteTime | Select-Object -Last 1
if ($newest) {
  Write-Host "--- the newest installer log, $($newest.Name), written $($newest.LastWriteTime.ToString('HH:mm:ss')), now $(Get-Date -Format HH:mm:ss):"
  Get-Content -LiteralPath $newest.FullName -Tail 25 | ForEach-Object { Write-Host "    $_" }
}
$p.Kill($true)
Get-Process msiexec, smoke-* -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
exit 1
