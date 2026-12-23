# #5128 - a per-Machine run fails, and a program has the NEW roomlerd.exe open in
# the moment its rollback deletes that file: a scan of a file that has just been
# written. Windows Installer then leaves the delete for the boot, and puts the old
# file back at the same path some 20 ms later. Nothing in the rollback used to take
# that delete out, so the next restart left no roomlerd.exe.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
# Opens the file that comes to the path in the place of the one that is there now,
# to read it, sharing read only, and lets go as soon as Windows has its delete down
# for the boot: that is in the rollback, before the old file is back.
$undoExe = Join-Path $env:RUNNER_TEMP 'smoke-undo-holder.exe'
@'
using System; using System.IO; using System.Runtime.InteropServices; using System.Threading; using Microsoft.Win32; using Microsoft.Win32.SafeHandles;
static class P {
  [StructLayout(LayoutKind.Sequential)] struct Info { public uint Attributes; public long Created, Accessed, Written; public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow; }
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint how, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetFileInformationByHandle(SafeFileHandle h, out Info info);
  // Asks for attributes only and shares everything: in nobody's way.
  static string Id(string path) {
    using (var h = CreateFileW(path, 0x80, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
      Info i; return !h.IsInvalid && GetFileInformationByHandle(h, out i) ? i.IndexHigh + "-" + i.IndexLow : null;
    }
  }
  static bool DeleteWaits(string path) {
    using (var key = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\Session Manager"))
      foreach (var name in new[] { "PendingFileRenameOperations", "PendingFileRenameOperations2" }) {
        var ops = key.GetValue(name) as string[]; if (ops == null) continue;
        for (int i = 0; i + 1 < ops.Length; i += 2) if (ops[i + 1] == "" && ops[i].EndsWith(path, StringComparison.OrdinalIgnoreCase)) return true;
      }
    return false;
  }
  static int Main(string[] a) {
    var until = DateTime.UtcNow.AddSeconds(150);
    string was = Id(a[0]); File.WriteAllText(a[1], "was " + was);
    FileStream f = null; string now = null;
    while (f == null) {
      if (DateTime.UtcNow > until || File.Exists(a[1] + ".stop")) return 2;
      now = Id(a[0]);
      if (now == null || now == was) { Thread.Sleep(1); continue; }
      try { f = new FileStream(a[0], FileMode.Open, FileAccess.Read, FileShare.Read); } catch (IOException) { } catch (UnauthorizedAccessException) { }
    }
    File.WriteAllText(a[1] + ".open", DateTime.UtcNow.ToString("HH:mm:ss.fff") + " the new file, " + now);
    while (!DeleteWaits(a[0])) if (DateTime.UtcNow > until || File.Exists(a[1] + ".stop")) { f.Dispose(); return 3; }
    f.Dispose();
    File.WriteAllText(a[1] + ".released", DateTime.UtcNow.ToString("HH:mm:ss.fff") + " its delete waits for the boot");
    return 0;
  }
}
'@ | Set-Content -LiteralPath "$undoExe.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo "/out:$undoExe" "$undoExe.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }

# One run that fails at EnableSystemContext, which this script's packages refuse,
# with the new file held as above. $label's rollback has to have left the delete.
function Invoke-FailedRun([string]$label, [string]$arguments, [switch]$Held) {
  if ($Held) {
    if (Get-Deletes) { throw "${label}: a delete of roomlerd.exe is pending before the run, so this cell cannot tell its own apart" }
    $flag = Join-Path $env:RUNNER_TEMP "$label.undo"
    $p = Start-Process -FilePath $undoExe -ArgumentList "`"$exe`" `"$flag`"" -PassThru -WindowStyle Hidden
    $null = $p.Handle
    foreach ($i in 1..200) { if ((Test-Path -LiteralPath $flag) -or $p.HasExited) { break }; Start-Sleep -Milliseconds 50 }
  }
  $exit = Invoke-Run $label "$arguments /qn /norestart ENABLE_SYSTEM_CONTEXT=1"
  if ($Held) {
    Set-Content -LiteralPath "$flag.stop" -Value 'stop'; $null = $p.WaitForExit(10000)
    foreach ($say in "$flag.open", "$flag.released") { if (Test-Path -LiteralPath $say) { Write-Host "${label}: $([IO.Path]::GetExtension($say).Trim('.')) $(Get-Content -LiteralPath $say -Raw)" } }
  }
  Select-String -LiteralPath (Join-Path $logDir "$label.log") -Pattern 'roomler_msi_ca: (list|spare|older|finished):', 'Info 190[234]\..*roomlerd\.exe', 'Executing op: (FileUndoRebootReplace|FileRemove|FileCopy)\(.*\\roomlerd\.exe', 'CustomAction \w+ returned actual error' |
    ForEach-Object { Write-Host "$($_.LineNumber): $($_.Line.Trim())" }
  Get-Pending | ForEach-Object { Write-Host "${label}: pending: $_" }
  if ($exit -ne 1603) { throw "${label}: msiexec exited $exit, want 1603, or this cell proves nothing" }
  if ($Held -and -not (Test-Path -LiteralPath "$flag.released")) { throw "${label}: the rollback left no delete of the held file ($($p.ExitCode)), so this cell proves nothing" }
  if (-not (Test-Path -LiteralPath $exe)) { throw "${label}: there is no roomlerd.exe" }
}

# A repair that works takes every delete of a file it leaves out (#4196).
function Clear-Deletes([string]$label) {
  if ((Invoke-Run $label "/fa `"$n1`" /qn") -notin 0, 3010 -or (Get-Deletes)) { throw "${label}: a delete of roomlerd.exe is still pending: $(@(Get-Deletes) -join '; ')" }
}

$n1 = New-Release '0.4.9201' 'n1.msi'
$n2 = New-Release '0.4.9202' 'n2.msi'
foreach ($m in $n1, $n2) { Set-RefusedStep $m 'EnableSystemContext' 'enable-system-context' }
Invoke-Msi '/i' $n1 (Join-Path $logDir 'undo-0-first.log') ''
Assert-Mode 'undo-0-first' $false '0.4.9201'
if (Get-Deletes) { throw "undo-0-first: a delete of roomlerd.exe is pending already: $(@(Get-Deletes) -join '; ')" }

# 1. An upgrade.
Invoke-FailedRun 'undo-1-upgrade' "/i `"$n2`"" -Held
Assert-Mode 'undo-1-upgrade' $false '0.4.9201'
$boot = Get-AfterBoot
Write-Host "undo-1-upgrade: the boot would leave $boot"
if ($boot -ne 'the file at the path') { Add-Wrong "undo-1-upgrade: the boot would leave $boot" }

# 2. A control, which holds without the fix too: a run over the installed product, as
#    the one that finishes a held update is. Its undo copies the old file over the
#    new one, and where that is held it leaves a delete AND that copy's rename behind
#    it: the boot puts the old file in.
Clear-Deletes 'undo-2-clean'
Invoke-FailedRun 'undo-2-reinstall' "/i `"$n1`" REINSTALL=ALL REINSTALLMODE=amus" -Held
Assert-Mode 'undo-2-reinstall' $false '0.4.9201'
$boot = Get-AfterBoot
Write-Host "undo-2-reinstall: the boot would leave $boot"
if ($boot -ne 'the file at the path' -and $boot -notlike 'TBM*.tmp') { Add-Wrong "undo-2-reinstall: the boot would leave $boot" }

# 3. The control: a delete that was there before the install is somebody else's
#    business, and a rollback leaves what it found.
Clear-Deletes 'undo-3-clean'
Add-Type -Namespace Smoke -Name Boot -MemberDefinition '[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern bool MoveFileExW(string from, IntPtr to, uint flags);'
if (-not [Smoke.Boot]::MoveFileExW($exe, [IntPtr]::Zero, 4)) { throw "MoveFileEx: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
$was = @(Get-Deletes)
Invoke-FailedRun 'undo-3-from-before' "/i `"$n2`""
if ((@(Get-Deletes) -join '|') -ne ($was -join '|')) { Add-Wrong "undo-3-from-before: the delete from before the install was $($was -join '; '), and is $(@(Get-Deletes) -join '; ')" }
Clear-Deletes 'undo-3-clean-again'

if ((Invoke-Run 'undo-9-uninstall' "/x `"$n1`" /qn") -notin 0, 3010) { throw 'undo-9-uninstall failed' }
if ($wrong) { throw "#5128: $($wrong -join ' | ')" }
Write-Host 'OK: a file held while a rollback deletes it costs no roomlerd.exe at the next boot'
