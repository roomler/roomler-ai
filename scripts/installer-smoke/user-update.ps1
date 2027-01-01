# #5367, #5355 - an update of the per-user package on an account that is no administrator:
# it does not begin where another program holds a file of ours, our own files are out of
# its way, and it closes no program that is not ours.
#
# This build under other versions, on accounts of this file's own: those of two-accounts.ps1,
# which runs before it, are still there. Runs on a throwaway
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
# everything ("all"). It ends when it is told to.
$otherExe = Join-Path $share 'smoke-other.exe'
@'
static class P {
  static int Main(string[] a) {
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

  # With Restart Manager as Windows has it: this script switches nothing off. In a build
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
