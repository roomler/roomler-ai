# #5367, #5355 - an update of the per-user package on an account that is no administrator:
# it does not begin where another program holds a file of ours, our own files are out of
# its way, and it closes no program that is not ours.
#
# This build under other versions, and two published packages, on accounts of this file's
# own: those of two-accounts.ps1, which runs before it, are still there. Runs on a throwaway
# Windows runner, as an administrator, with no Roomler product installed.
param([string]$Build)
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "$env:SystemDrive\smoke-5367"
New-Item -ItemType Directory -Path $share -Force | Out-Null
if (-not $Build) {
  $found = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'fr133\branch-*-peruser.msi'))
  if ($found.Count -ne 1) { throw 'want the per-user MSI of the FR-133 step' }
  $Build = $found[0].FullName
}
$branch = $Build
$issue = '#5367, a per-user update and a file in use'
. "$PSScriptRoot\per-user.ps1"

# Somebody else's program: it has a file open to read it, and lets others read it alone, or
# everything ("all"). It ends when it is told to. Or it writes down every change of the
# account's entry that starts the desktop app at the sign-in ("entry").
$otherExe = Join-Path $share 'smoke-other.exe'
@'
static class P {
  static int Entry(string file) {
    string was = null;
    for (;;) {
      bool last = System.IO.File.Exists(file + ".stop");
      string now = null;
      using (var run = Microsoft.Win32.Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Run")) if (run != null) now = run.GetValue("Roomler Desktop") as string;
      now = now ?? "none";
      if (now != was) System.IO.File.AppendAllText(file, System.DateTime.Now.ToString("HH:mm:ss.fff") + " " + now + System.Environment.NewLine);
      was = now;
      if (last) { System.IO.File.WriteAllText(file + ".left", "left"); return 0; }
      System.Threading.Thread.Sleep(5);
    }
  }
  static int Main(string[] a) {
    if (a[0] == "entry") return Entry(a[1]);
    var share = a[2] == "all" ? System.IO.FileShare.ReadWrite | System.IO.FileShare.Delete : System.IO.FileShare.Read;
    using (var f = new System.IO.FileStream(a[0], System.IO.FileMode.Open, System.IO.FileAccess.Read, share)) {
      f.ReadByte();
      System.IO.File.WriteAllText(a[1], System.Diagnostics.Process.GetCurrentProcess().Id.ToString());
      while (!System.IO.File.Exists(a[1] + ".stop")) System.Threading.Thread.Sleep(50);
    }
    return 0;
  }
}
'@ | Set-Content -LiteralPath "$otherExe.cs" -Encoding ascii
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo "/out:$otherExe" "$otherExe.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
# As $who, on the file $name of its package. Hands back the pid.
function Start-Other($who, [string]$label, [string]$name, [string]$shares) {
  $flag = "$theirLogs\$label.open"
  $null = Invoke-Person $who "$label-other" "Start-Process -WindowStyle Hidden -FilePath '$otherExe' -ArgumentList `"```"`$env:LOCALAPPDATA\Programs\Roomler\$name```" ```"$flag```" $shares`""
  foreach ($i in 1..100) { if ((Test-Path -LiteralPath $flag) -and (Get-Content -LiteralPath $flag)) { break }; Start-Sleep -Milliseconds 100 }
  $other = [int](Get-Content -LiteralPath $flag -ErrorAction SilentlyContinue)
  if (-not $other -or -not (Get-Process -Id $other -ErrorAction SilentlyContinue)) { throw "${label}: the other program does not have $name open: this cell proves nothing" }
  $other
}
function Stop-Other([string]$label, [int]$other) {
  Set-Content -LiteralPath "$theirLogs\$label.open.stop" -Value 'stop'
  Wait-Process -Id $other -Timeout 15 -ErrorAction SilentlyContinue
  if (Get-Process -Id $other -ErrorAction SilentlyContinue) { throw "${label}: the other program does not end" }
}
# The desktop app's entry for the sign-in of $who, as our own steps write it, with a stand-in
# for the app, which no package brings; and who watches the entry from then on.
function Start-Entry($who, [string]$label) {
  $file = "$theirLogs\$label.entry"
  $null = Invoke-Person $who $label (@'
$app = "$env:LOCALAPPDATA\Programs\Roomler\roomler-desktop.exe"
Copy-Item -LiteralPath 'OTHER' -Destination $app
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
if (-not (Test-Path $run)) { New-Item $run -Force | Out-Null }
Set-ItemProperty $run -Name 'Roomler Desktop' -Value "`"$app`" --autostart"
Start-Process -WindowStyle Hidden -FilePath 'OTHER' -ArgumentList 'entry "FILE"'
'@).Replace('OTHER', $otherExe).Replace('FILE', $file)
  foreach ($i in 1..100) { if ((Test-Path -LiteralPath $file) -and (Get-Content -LiteralPath $file)) { break }; Start-Sleep -Milliseconds 100 }
  $seen = @(Get-Seen $label)
  if ($seen.Count -ne 1 -or $seen[0] -notlike '"*\Programs\Roomler\roomler-desktop.exe" --autostart') { throw "${label}: the entry is '$($seen -join "', '")': this cell proves nothing" }
  $seen[0]
}
# What the entry was, one after the other, without the times.
function Get-Seen([string]$label) { @(Get-Content -LiteralPath "$theirLogs\$label.entry" -ErrorAction SilentlyContinue | ForEach-Object { $_ -replace '^\S+ ', '' }) }
function Stop-Entry([string]$label) {
  $file = "$theirLogs\$label.entry"
  Set-Content -LiteralPath "$file.stop" -Value 'stop'
  foreach ($i in 1..100) { if (Test-Path -LiteralPath "$file.left") { break }; Start-Sleep -Milliseconds 100 }
  Get-Content -LiteralPath $file | ForEach-Object { Write-Host "  $label | $_" }
  if (-not (Test-Path -LiteralPath "$file.left")) { throw "${label}: nobody watched the entry to the end: this cell proves nothing" }
}
function Test-Registered([string]$label, $state, [string]$version) {
  if ("$($state.Records.Versions)" -ne $version) { Add-Wrong "${label}: registered '$($state.Records.Versions -join ', ')', want $version" }
}
function Test-Said([string]$label, [string]$line) {
  if (-not (Select-String -LiteralPath "$theirLogs\$label.log" -SimpleMatch "roomler_msi_ca: $line" -Quiet)) { Add-Wrong "${label}: its log has no '$line'" }
}

$policyWas = Enable-UserInstalls
$old = New-Build '0.4.9601' 'old.msi' @()
$new = New-Build '0.4.9602' 'new.msi' @()
# As a package from before #5355 is: Restart Manager may close whoever is in its way.
$before = New-Build '0.4.9600' 'before.msi' @("DELETE FROM ``Property`` WHERE ``Property``='MSIRESTARTMANAGERCONTROL'")
$fails = New-FailingBuild '0.4.9603' 'fails.msi'
$newer = New-Build '0.4.9604' 'newer.msi' @()
# An update as before #5367: the old version's files are at their paths as it is removed.
$notAside = New-Build '0.4.9605' 'not-aside.msi' @("DELETE FROM ``InstallExecuteSequence`` WHERE ``Action``='MoveFilesAside'")
try {
  $one = New-One 'smoke-5367'
  $sum = (Invoke-TheirMsi $one 'sums' '/i' $new '').Sum
  if (-not $sum) { throw 'this build does not install' }
  Uninstall $one 'sums-out' $new

  Invoke-Cell 'another program holds roomlerd.exe: the update does not begin, and the next try goes through' {
    $one = New-One "smoke-5367-$script:cell"
    Install-First $one 'held-1' $old $sum
    $other = Start-Other $one 'held-2' 'roomlerd.exe' 'read'
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $state = Invoke-TheirMsi $one 'held-3-update' '/i' $new ''
    if ($state.Exit -ne 1602) { Add-Wrong "held-3-update: exited $($state.Exit), want 1602" }
    if ($clock.Elapsed.TotalSeconds -gt 90) { Add-Wrong "held-3-update: it took $([int]$clock.Elapsed.TotalSeconds) s" }
    Test-Whole 'held-3-update' $state $sum
    Test-Registered 'held-3-update' $state '0.4.9601'
    Test-Said 'held-3-update' 'look: roomlerd.exe is open in smoke-other.exe'
    if (-not (Get-Process -Id $other -ErrorAction SilentlyContinue)) { Add-Wrong 'held-3-update: the other program was closed' }
    Stop-Other 'held-2' $other
    $state = Update $one 'held-4-update' $new $sum
    Test-Registered 'held-4-update' $state '0.4.9602'
    Uninstall $one 'held-5-out' $new
  }

  Invoke-Cell 'another program holds a file that stays the same: the update goes through' {
    $one = New-One "smoke-5367-$script:cell"
    Install-First $one 'same-1' $old $sum
    $other = Start-Other $one 'same-2' 'wintun.dll' 'read'
    $state = Update $one 'same-3-update' $new $sum
    Test-Registered 'same-3-update' $state '0.4.9602'
    if (-not (Get-Process -Id $other -ErrorAction SilentlyContinue)) { Add-Wrong 'same-3-update: the other program was closed' }
    Stop-Other 'same-2' $other
    Uninstall $one 'same-4-out' $new
  }

  # How accounts lost their registration before #5367: a published update met a file that
  # another program held, and Windows lists no Roomler any more. The next update brings it
  # back, but Windows Installer still counts the lost one as a user of every file, and leaves
  # them at the uninstall: that uninstall's own last step takes them (#5368). The lost one is
  # 0.4.263 or newer here: one from before has no component that holds a file of today's.
  Invoke-Cell 'a registration that a published update lost, then this build over it, then one uninstall' {
    $one = New-One "smoke-5367-$script:cell"
    $was, $loses = (Save-Published '0.4.270'), (Save-Published '0.4.271')
    $state = Invoke-TheirMsi $one 'lost-1' '/i' $was ''
    if ($state.Exit -ne 0) { throw "lost-1: exited $($state.Exit): this cell proves nothing" }
    $other = Start-Other $one 'lost-2' 'roomlerd.exe' 'read'
    # Restart Manager would close that program, and nothing would be lost. Off by the policy,
    # for this run alone: a property does not reach the removal of the old version.
    Disable-RestartManager
    try { $state = Invoke-TheirMsi $one 'lost-3-update' '/i' $loses '' } finally {
      Remove-ItemProperty -Path $installerPolicy -Name 'DisableAutomaticApplicationShutdown'
    }
    Stop-Other 'lost-2' $other
    if ($state.Exit -ne 1603 -or $state.Records.Versions) { throw "lost-3-update: exited $($state.Exit), registered '$($state.Records.Versions)': this cell proves nothing" }
    $state = Update $one 'lost-4-update' $new $sum
    Test-Registered 'lost-4-update' $state '0.4.9602'
    Test-NothingAside 'lost-4-update' $state
    Uninstall $one 'lost-5-out' $new
  }

  # With Restart Manager as Windows has it: nothing here switches it off. In a build
  # without the change that program is closed, and the runner's own can be too.
  # The first update from a package without it counts too: the old version is removed by that
  # package's own settings, but it meets no file of ours that anybody has open.
  foreach ($from in @('lives', 'this build', $old), @('first', 'a package from before #5355', $before)) {
    $tag, $what, $msi = $from
    Invoke-Cell "a program that has roomlerd.exe open and is in nobody's way is not closed, in an update from $what" {
      $one = New-One "smoke-5367-$script:cell"
      Install-First $one "$tag-1" $msi $sum
      $other = Start-Other $one "$tag-2" 'roomlerd.exe' 'all'
      $null = Update $one "$tag-3-update" $new $sum
      # The old version's own step takes the account's task and its entry for the sign-in. It
      # has no part in an update: its program is aside.
      if (-not (Select-String -LiteralPath "$theirLogs\$tag-3-update.log" -SimpleMatch 'Note: 1: 1721 2: UnregisterAutostart' -Quiet)) { Add-Wrong "${tag}-3-update: the old version's UnregisterAutostart ran" }
      if (-not (Get-Process -Id $other -ErrorAction SilentlyContinue)) { throw "${tag}-3-update: the other program was closed" }
      $state = Invoke-TheirMsi $one "$tag-4-out" '/x' $new ''
      if ($state.Exit -ne 0) { Add-Wrong "${tag}-4-out: exited $($state.Exit)" }
      if (-not (Get-Process -Id $other -ErrorAction SilentlyContinue)) { Add-Wrong "${tag}-4-out: the other program was closed" }
      Stop-Other "$tag-2" $other
    }
  }

  # #5445 - before #5367 an update ran the old version's own UnregisterAutostart, which takes
  # the account's entry for the sign-in, and the new version wrote it again a few seconds
  # later: a sign-in in between started no desktop app. Before and after an update the entry
  # is the same either way, so it is watched, and the control is such an update.
  foreach ($to in @('stays', 'an update', $new), @('goes', 'the control, an update that moves no file aside', $notAside)) {
    $tag, $what, $msi = $to
    Invoke-Cell "the entry that starts the desktop app at the sign-in, in $what" {
      $one = New-One "smoke-5367-$script:cell"
      Install-First $one "$tag-1" $old $sum
      $entry = Start-Entry $one "$tag-2"
      if ($tag -eq 'stays') { $null = Update $one "$tag-3-update" $msi $sum } else { Install-First $one "$tag-3-update" $msi $sum }
      $seen = @(Get-Seen "$tag-2")
      # A real uninstall takes the entry. The stand-in goes before it: no package knows it.
      $null = Invoke-Person $one "$tag-4-app" 'Remove-Item -LiteralPath "$env:LOCALAPPDATA\Programs\Roomler\roomler-desktop.exe"'
      Uninstall $one "$tag-5-out" $msi
      Stop-Entry "$tag-2"
      if ($tag -eq 'goes') {
        if ("$seen" -ne "$entry none $entry") { throw "$tag-3-update: the entry was '$($seen -join "', '")', want it gone and back: the cell before proves nothing" }
      } elseif ("$seen" -ne $entry) { Add-Wrong "$tag-3-update: the entry was '$($seen -join "', '")', want it there all the time" }
      if (@(Get-Seen "$tag-2")[-1] -ne 'none') { Add-Wrong "$tag-5-out: the entry is still there after an uninstall" }
    }
  }

  Invoke-Cell 'an update that fails at its last step puts every file back, and nothing stays aside' {
    $one = New-One "smoke-5367-$script:cell"
    Install-First $one 'back-1' $old $sum
    $other = Start-Other $one 'back-2' 'roomler.exe' 'all'
    $state = Invoke-TheirMsi $one 'back-3-update' '/i' $fails ''
    if ($state.Exit -ne 1603) { throw "back-3-update: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'back-3-update' $state $sum
    Test-NothingAside 'back-3-update' $state
    Stop-Other 'back-2' $other
    # The files are the old version's, and what Windows has registered is the one that failed. No
    # later version can take that entry away (docs/installation.md, "It does not remove the stale
    # entry"), and it was so before #5367. The next newer version goes over both.
    Test-Registered 'back-3-update' $state '0.4.9603'
    $state = Update $one 'back-4-update' $newer $sum
    Test-Registered 'back-4-update' $state '0.4.9603 0.4.9604'
    Test-NothingAside 'back-4-update' $state
    $state = Invoke-TheirMsi $one 'back-5-out' '/x' $newer ''
    if ($state.Exit -ne 0) { Add-Wrong "back-5-out: exited $($state.Exit)" }
  }
} finally {
  Restore-UserInstalls $policyWas
}
Complete-Cells 'an update begins only where nobody holds a file it replaces, and closes nobody''s program'
