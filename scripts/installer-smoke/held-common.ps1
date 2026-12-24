# #5122 - what the cells of installer-smoke's job "windows-held-files" share: a
# program that holds roomlerd.exe, one check by the installed daemon's own
# updater, and the feed it reads. Dot-source it. Its own helpers come from the
# main Windows job, by artifact (INSTALLER_RUN, PM_CELLS).
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$folder = "$env:ProgramFiles\Roomler"
$exe = Join-Path $folder 'roomlerd.exe'
$record = "$env:LOCALAPPDATA\roomler\roomler\data\logs\last-install.json"

# Somebody else's program: it opens a file to read it, sharing read only, until
# it is told to stop, or for so many seconds after the service has stopped, or (-1)
# until one more file than before waits to be renamed onto that one at the boot.
$holderExe = Join-Path $env:RUNNER_TEMP 'smoke-holder.exe'
@'
[assembly: System.Reflection.AssemblyTitle("smoke-holder")]
static class P {
  static System.Collections.Generic.HashSet<string> Onto(string path) {
    var from = new System.Collections.Generic.HashSet<string>();
    using (var key = Microsoft.Win32.Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\Session Manager"))
      foreach (var name in new[] { "PendingFileRenameOperations", "PendingFileRenameOperations2" }) {
        var ops = key.GetValue(name) as string[]; if (ops == null) continue;
        for (int i = 0; i + 1 < ops.Length; i += 2) if (ops[i + 1].EndsWith(path, System.StringComparison.OrdinalIgnoreCase)) from.Add(ops[i]);
      }
    return from;
  }
  static int Main(string[] a) {
    var before = Onto(a[0]);
    using (var f = new System.IO.FileStream(a[0], System.IO.FileMode.Open, System.IO.FileAccess.Read, System.IO.FileShare.Read)) {
      f.ReadByte();
      System.IO.File.WriteAllText(a[1], "open");
      int after = int.Parse(a[2]);
      while (!System.IO.File.Exists(a[1] + ".stop")) {
        if (after < 0 && !Onto(a[0]).IsSubsetOf(before)) break;
        if (after > 0 && new System.ServiceProcess.ServiceController("Roomler").Status == System.ServiceProcess.ServiceControllerStatus.Stopped) { System.Threading.Thread.Sleep(after * 1000); break; }
        System.Threading.Thread.Sleep(after < 0 ? 5 : 50);
      }
    }
    return 0;
  }
}
'@ | Set-Content -LiteralPath "$holderExe.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /r:System.ServiceProcess.dll "/out:$holderExe" "$holderExe.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
function Start-Holder([string]$label, [int]$secondsAfterTheStop = 0) {
  $flag = Join-Path $env:RUNNER_TEMP "$label.hold"
  $p = Start-Process -FilePath $holderExe -ArgumentList "`"$exe`" `"$flag`" $secondsAfterTheStop" -PassThru -WindowStyle Hidden
  $null = $p.Handle
  foreach ($i in 1..200) { if ((Test-Path -LiteralPath $flag) -or $p.HasExited) { break }; Start-Sleep -Milliseconds 50 }
  if ($p.HasExited -or -not (Test-Path -LiteralPath $flag)) { throw "${label}: the holder did not open $exe, so this cell proves nothing" }
  [pscustomobject]@{ P = $p; Flag = $flag }
}
# Its process has ended with this, and so has its handle.
function Stop-Holder($h) {
  Set-Content -LiteralPath "$($h.Flag).stop" -Value 'stop'
  if (-not $h.P.WaitForExit(10000)) { throw "the holder (pid $($h.P.Id)) did not end within 10 s, so roomlerd.exe is still held" }
}

# Whether somebody keeps a file from being moved away, asked as the updater asks
# (`is_held`, agents/roomlerd/src/held_files.rs), and who has it open, whatever they
# share, asked as the package asks (`using_one`, agents/roomler-msi-ca/src/service.rs).
Add-Type -Namespace Smoke -Name OpenFile -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security, uint how, uint flags, IntPtr template);
[DllImport("ntdll.dll")] static extern int NtQueryInformationFile(Microsoft.Win32.SafeHandles.SafeFileHandle file, [Out] IntPtr[] io, [Out] IntPtr[] answer, int size, int what);
public static bool IsHeld(string path) {
  using (var file = CreateFileW(path, 0x10000, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) return file.IsInvalid && Marshal.GetLastWin32Error() == 32;
}
public static int[] Pids(string path) {
  using (var file = CreateFileW(path, 0x80, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
    var answer = new IntPtr[1024];
    if (file.IsInvalid || NtQueryInformationFile(file, new IntPtr[2], answer, answer.Length * IntPtr.Size, 47) < 0) return new int[0];
    var pids = new int[(int)(answer[0].ToInt64() & 0xffff)];
    for (int i = 0; i < pids.Length; i++) pids[i] = (int)answer[i + 1].ToInt64();
    return pids;
  }
}
'@
# Everybody else who has roomlerd.exe open now, not this script; who runs from it says so.
function Get-OpenBy {
  $by = @(foreach ($id in [Smoke.OpenFile]::Pids($exe)) {
    if ($id -eq $PID) { continue }
    $p = Get-Process -Id $id -ErrorAction SilentlyContinue
    "$(if ($p) { $p.ProcessName } else { 'a process that is gone' }) ($id$(if ($p.Path -eq $exe) { ', runs from it' }))"
  })
  if ($by) { $by -join ', ' } else { 'nobody any more' }
}
# Until nobody has kept roomlerd.exe from being moved away for 2 s: the holder has ended,
# and a scan that came meanwhile too. It says who that was.
function Wait-LetGo([string]$label) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $free = $null; $who = @()
  while ($null -eq $free -or $clock.Elapsed.TotalSeconds - $free -lt 2) {
    if ([Smoke.OpenFile]::IsHeld($exe)) {
      $free = $null
      $now = Get-OpenBy
      if ($who -notcontains $now) { $who += $now; Write-Host ("{0}: {1:n1} s after the holder, roomlerd.exe is held by {2}" -f $label, $clock.Elapsed.TotalSeconds, $now) }
      if ($clock.Elapsed.TotalSeconds -ge 60) { throw "${label}: 60 s after the holder has ended roomlerd.exe is still held, by $now; seen meanwhile: $($who -join ' | ')" }
    } elseif ($null -eq $free) { $free = $clock.Elapsed.TotalSeconds }
    Start-Sleep -Milliseconds 50
  }
  Write-Host ("{0}: roomlerd.exe is free since {1:n1} s after the holder" -f $label, $free)
}

$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5122, a held file::$what" }
function Read-Record { try { Get-Content -LiteralPath $record -Raw -ErrorAction Stop | ConvertFrom-Json } catch { $null } }
# What is at the path, by its file id: Windows Installer puts another file there.
function Get-FileId { (& fsutil.exe file queryFileID $exe | Out-String).Trim() }
function Get-ServicePid { (Get-CimInstance Win32_Service -Filter "Name='Roomler'" -OperationTimeoutSec 30).ProcessId }
# The renames onto roomlerd.exe that wait for the boot.
function Get-Onto {
  $sm = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
  foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) { if ($ops[$i + 1] -like "*$exe") { "$($ops[$i]) -> $($ops[$i + 1])" } }
  }
}
# Every pending operation that names roomlerd.exe or is one of Windows Installer's
# copies beside it, and the deletes of roomlerd.exe among them.
function Get-Pending {
  $sm = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
  foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) {
      if ("$($ops[$i])|$($ops[$i + 1])" -like "*$folder\*") { "$($ops[$i]) -> $(if ($ops[$i + 1]) { $ops[$i + 1] } else { '(delete)' })" }
    }
  }
}
function Get-Deletes { Get-Pending | Where-Object { $_ -like "*$exe -> (delete)" } }
# What the boot would leave if somebody had removed these copies by then, as a
# cleanup tool does with a file named *.tmp. They are put back afterwards.
function Get-AfterBootWithout([string[]]$copies) {
  $there = @($copies | ForEach-Object { Join-Path $folder $_ } | Where-Object { Test-Path -LiteralPath $_ })
  $there | ForEach-Object { Move-Item -LiteralPath $_ -Destination "$_.away" }
  try { Get-AfterBoot } finally { $there | ForEach-Object { Move-Item -LiteralPath "$_.away" -Destination $_ } }
}
# Where an install still runs, the service's host looks at what is pending a minute
# later, so a cell that waits for its look starts with none.
function Wait-NoInstall([string]$label) {
  $free = [Diagnostics.Stopwatch]::StartNew()
  while ($free.Elapsed.TotalSeconds -lt 120) {
    $m = $null
    if (-not [Threading.Mutex]::TryOpenExisting('Global\_MSIExecute', [ref]$m)) { break }
    $m.Dispose(); Start-Sleep -Milliseconds 250
  }
  Write-Host ("{0}: Windows Installer's mutex was gone after {1:n1} s" -f $label, $free.Elapsed.TotalSeconds)
}
# The service, stopped and started again: its host looks at both ends.
function Restart-Host([string]$label) {
  Wait-NoInstall $label
  Restart-Service -Name Roomler -Force
  Start-Sleep -Seconds 20
  Write-Host "${label}: 20 s after the restart of the service"
}

# What the boot leaves at roomlerd.exe's path, by the pending operations in their
# order: a delete takes the file, and a rename does nothing where its file is not
# there, or without `!` where one is at the path.
function Get-AfterBoot {
  $sm = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
  $at = 'the file at the path'
  foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) {
      if ($ops[$i + 1] -like "*$exe") {
        $from = $ops[$i] -replace '^.*?\\\?\?\\', ''
        if (-not (Test-Path -LiteralPath $from)) { Write-Host "pending onto roomlerd.exe, but not there: $from" }
        elseif ($at -eq 'no file' -or $ops[$i + 1].StartsWith('!')) { $at = Split-Path -Leaf $from }
      }
      elseif ($ops[$i] -like "*$exe" -and -not $ops[$i + 1]) { $at = 'no file' }
    }
  }
  $at
}
# msiexec to its end; its exit code.
function Invoke-Run([string]$label, [string]$arguments) {
  try {
    Invoke-Installer -Label "msiexec, $label" -FilePath 'msiexec.exe' -Log (Join-Path $logDir "$label.log") -NoAnnotation -Tail 0 -Arguments "$arguments /l*v `"$(Join-Path $logDir "$label.log")`""
    0
  } catch {
    if ($_.Exception.Message -notmatch ' exited (\d+)\b') { throw }
    [int]$Matches[1]
  }
}
# One update check by the installed daemon's own updater, to the end of the
# watcher of the install it starts, if it starts one.
function Invoke-Update([string]$label) {
  $before = Read-Record
  $since = [DateTime]::UtcNow
  $was = @{ Id = Get-FileId; Pid = Get-ServicePid }
  $env:ROOMLERD_UPDATE_URL = "$feed/releases"
  try { $said = @(& $exe self-update | ForEach-Object { "$_" }) } finally { Remove-Item Env:ROOMLERD_UPDATE_URL }
  $said | ForEach-Object { Write-Host "${label}: $_" }
  if ($LASTEXITCODE -ne 0) { throw "${label}: self-update exited $LASTEXITCODE" }
  $started = [bool]($said -match 'Spawning')
  if ($started) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
      $r = Read-Record
      if ($r -and $r.started_unix -ne $before.started_unix -and $r.status -ne 'InProgress' -and -not (Get-Process -Name 'roomlerd-watch*' -ErrorAction SilentlyContinue)) { break }
      if ($clock.Elapsed.TotalSeconds -gt 200) { Save-InstallerEvidence $label; throw "${label}: the watcher had not ended 200 s after the self-update" }
      Start-Sleep -Milliseconds 500
    }
    Copy-Item -LiteralPath "$($r.installer_path).log" -Destination (Join-Path $logDir "$label.log") -Force -ErrorAction SilentlyContinue
  }
  $r = Read-Record
  Copy-Item -LiteralPath $record -Destination (Join-Path $logDir "last-install-$label.json") -Force -ErrorAction SilentlyContinue
  $stops = @(Get-InstallerLog $since 'stopped for the upgrade service=')
  $out = [pscustomobject]@{
    Said = $said -join ' '; Started = $started; Record = $r
    NewFile = (Get-FileId) -ne $was.Id; NewProcess = (Get-ServicePid) -ne $was.Pid; Stops = $stops.Count
  }
  Write-Host "${label}: an install $(if ($started) { "ran, exit $($r.installer_exit_code), $($r.status)" } else { 'did not run' }); our own stop: $($stops.Count); roomlerd.exe $(if ($out.NewFile) { 'replaced' } else { 'as it was' }); the service $(if ($out.NewProcess) { 'started again' } else { 'ran on' })"
  Write-Host "${label}: the record's note: $($r.note)"
  $out
}

# The feed the updater reads and the server install.ps1 asks, on this machine.
$source = Get-Content 'agents/roomlerd/src/code_signature.rs' -Raw
if ($source -notmatch 'pub const EXPECTED_PUBLISHER: &str = "([^"]+)"') { throw 'EXPECTED_PUBLISHER is not where this step reads it' }
$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$($Matches[1])" -CertStoreLocation Cert:\LocalMachine\My -NotAfter (Get-Date).AddHours(3)
$public = Join-Path $env:RUNNER_TEMP 'smoke-held.cer'
Export-Certificate -Cert $cert -FilePath $public | Out-Null
foreach ($store in 'Root', 'TrustedPublisher') { $null = Import-Certificate -FilePath $public -CertStoreLocation "Cert:\LocalMachine\$store" }
$feedDir = Join-Path $env:RUNNER_TEMP 'smoke-held-feed'
New-Item -ItemType Directory -Path "$feedDir\api\agent\installer\permachine" -Force | Out-Null
$port = 18122
$feed = "http://127.0.0.1:$port"
@'
import functools, http.server, sys
class H(http.server.SimpleHTTPRequestHandler):
    def guess_type(self, path):
        return 'application/octet-stream' if path.endswith('.msi') else 'application/json'
http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), functools.partial(H, directory=sys.argv[2])).serve_forever()
'@ | Set-Content -LiteralPath (Join-Path $env:RUNNER_TEMP 'smoke-feed.py') -Encoding ascii
# $path as the one release there is, signed with this job's own certificate.
function Publish-Release([string]$path, [string]$version) {
  $signed = Set-AuthenticodeSignature -FilePath $path -Certificate $cert -HashAlgorithm SHA256
  if ($signed.Status -ne 'Valid') { throw "signing ${path}: $($signed.Status) $($signed.StatusMessage)" }
  $asset = "roomlerd-$version-perMachine-x86_64-pc-windows-msvc.msi"
  Copy-Item -LiteralPath $path -Destination (Join-Path $feedDir $asset) -Force
  $digest = 'sha256:' + (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
  ConvertTo-Json -Depth 5 -InputObject @(@{
    tag_name = "agent-v$version"; draft = $false; prerelease = $false
    assets = @(@{ name = $asset; browser_download_url = "$feed/$asset"; size = (Get-Item -LiteralPath $path).Length; digest = $digest })
  }) | Set-Content -LiteralPath (Join-Path $feedDir 'releases') -Encoding utf8NoBOM
  ConvertTo-Json -InputObject @{ filename = $asset; uri = "/$asset"; digest = $digest } |
    Set-Content -LiteralPath "$feedDir\api\agent\installer\permachine\health" -Encoding utf8NoBOM
}
