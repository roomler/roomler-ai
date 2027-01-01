# #5348 - an account's uninstall of the per-user package takes everything it put there:
# with another account that has the same package, after updates in either order, and with
# an older version of the same account that is still registered.
#
# Published packages and this build, on accounts of this file's own that are no
# administrators, and for the cells with a daemon on this script's own account. Runs on a
# throwaway Windows runner, as an administrator, with no Roomler product installed.
# $Build: the per-user MSI under test, any one newer than the published ones here.
param([string]$Build)
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "$env:SystemDrive\smoke-5348"
New-Item -ItemType Directory -Path $share -Force | Out-Null
if (-not $Build) {
  $found = @(Get-ChildItem (Join-Path $env:RUNNER_TEMP 'fr133\branch-*-peruser.msi'))
  if ($found.Count -ne 1) { throw 'want the per-user MSI of the FR-133 step' }
  $Build = $found[0].FullName
}
$branch = $Build
$issue = '#5348, one package for more than one account'
. "$PSScriptRoot\per-user.ps1"

$policyWas = Enable-UserInstalls
Disable-RestartManager
$p261 = Save-Published '0.4.261'
$p262 = Save-Published '0.4.262'
$new = New-Build '0.4.9501' 'new.msi' @()
$later = New-Build '0.4.9502' 'later.msi' @()
$fails = New-FailingBuild '0.4.9503' 'fails.msi'
$last = New-Build '0.4.9504' 'last.msi' @()
# Its uninstall fails at the last step before the commit; an update to the next one goes.
$stays = New-Build '0.4.9501' 'stays.msi' @(
  "INSERT INTO ``CustomAction`` (``Action``, ``Type``, ``Source``, ``Target``) VALUES ('UninstallFails', $([int](Get-MsiValue $fails "SELECT ``Type`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")), '$(Get-MsiValue $fails "SELECT ``Source`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")', 'no-such-verb')",
  "INSERT INTO ``InstallExecuteSequence`` (``Action``, ``Condition``, ``Sequence``) VALUES ('UninstallFails', 'REMOVE=""ALL"" AND NOT UPGRADINGPRODUCTCODE', $([int](Get-MsiValue $fails "SELECT ``Sequence`` FROM ``InstallExecuteSequence`` WHERE ``Action``='InstallFinalize'") - 1))"
)
try {
  # roomlerd.exe of each package, so that a cell can tell whose files are there.
  $who = New-Person 'smoke-sums'
  $sums = @{}
  foreach ($msi in $p261, $p262, $new) {
    $label = "sums-$([IO.Path]::GetFileNameWithoutExtension($msi))"
    $state = Invoke-TheirMsi $who $label '/i' $msi ''
    if ($state.Exit -ne 0 -or -not $state.Sum) { throw "${label}: exited $($state.Exit)" }
    $sums[$msi] = $state.Sum
    $wantValues[$state.Sum] = @($state.Values)
    Uninstall $who "$label-uninstall" $msi
  }
  $sums[$later] = $sums[$last] = $sums[$stays] = $sums[$new]
  if (@($sums.Values | Sort-Object -Unique).Count -ne 3) { throw 'two packages have the same roomlerd.exe, so nothing here can tell them apart' }

  Invoke-Cell 'an older published version stays registered, and the uninstall takes everything' {
    $one = New-One; $old = Copy-Package $p262
    Install-First $one 'older-1-published' $old $sums[$p262]
    $null = Update-KeepingOlder $one 'older-2-update' $old $new $sums[$new]
    Uninstall $one 'older-3-uninstall' $new
  }

  Invoke-Cell 'that older version is removed later, by hand, and the current files stay' {
    $one = New-One; $old = Copy-Package $p262
    Install-First $one 'later-1-published' $old $sums[$p262]
    Show-Package (Update-KeepingOlder $one 'later-2-update' $old $new $sums[$new])
    $state = Invoke-TheirMsi $one 'later-3-older-out' '/x' $old ''
    if ($state.Exit -ne 0) { throw "later-3-older-out: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'later-3-older-out' $state $sums[$new] -NoTask
    Uninstall $one 'later-4-uninstall' $new
  }

  # From the second release with the change on, this is the older version there is.
  Invoke-Cell 'an older version of this build is removed later, and the current files stay' {
    $one = New-One; $old = Copy-Package $new
    Install-First $one 'both-1-older' $old $sums[$new]
    Show-Package (Update-KeepingOlder $one 'both-2-update' $old $later $sums[$later])
    $state = Invoke-TheirMsi $one 'both-3-older-out' '/x' $old ''
    if ($state.Exit -ne 0) { throw "both-3-older-out: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'both-3-older-out' $state $sums[$later] -NoTask
    Uninstall $one 'both-4-uninstall' $later
  }

  Invoke-Cell 'the same by sweep-old-versions' {
    $one = New-One; $old = Copy-Package $p261
    Install-First $one 'sweep-1-published' $old $sums[$p261]
    Show-Package (Update-KeepingOlder $one 'sweep-2-update' $old $new $sums[$new])
    $state = Invoke-Person $one 'sweep-3-older-out' '& "$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe" sweep-old-versions --flavour peruser; "EXIT $LASTEXITCODE"'
    if ($state.Records.Versions -contains '0.4.261') { throw 'sweep-3-older-out: 0.4.261 is still registered: this cell proves nothing' }
    Test-Whole 'sweep-3-older-out' $state $sums[$new]
    Uninstall $one 'sweep-4-uninstall' $new
  }

  foreach ($order in 'first', 'second') {
    Invoke-Cell "two accounts on one version, and the $order one uninstalls first" {
      $a, $b = New-Pair
      Install-First $a "same-$order-1-a" $new $sums[$new]
      Install-First $b "same-$order-1-b" $new $sums[$new]
      if ($order -eq 'second') { $a, $b = $b, $a }
      Uninstall $a "same-$order-2-out" $new
      Test-Whole "same-$order-3-other" (Get-State $b "same-$order-3-other") $sums[$new]
      Uninstall $b "same-$order-4-out" $new
    }
    foreach ($from in $p262, $new) {
      $to = if ($from -eq $new) { $later } else { $new }
      $name = "$([IO.Path]::GetFileNameWithoutExtension($from))-$order"
      Invoke-Cell "two accounts update from $([IO.Path]::GetFileName($from)), the $order one first" {
        $a, $b = New-Pair
        Install-First $a "$name-1-a" $from $sums[$from]
        Install-First $b "$name-1-b" $from $sums[$from]
        if ($order -eq 'second') { $a, $b = $b, $a }
        $null = Update $a "$name-2-update" $to $sums[$to]
        Test-Whole "$name-3-other" (Get-State $b "$name-3-other") $sums[$from]
        $state = Update $b "$name-4-update" $to $sums[$to]
        # Between two builds nothing older stays behind.
        if ($from -eq $new -and $state.Records.Users -ne 1) { Add-Wrong "$name-4-update: $($state.Records.Users) products count as users of the component, want 1" }
        Uninstall $b "$name-5-out" $to
        Test-Whole "$name-6-other" (Get-State $a "$name-6-other") $sums[$to]
        Uninstall $a "$name-7-out" $to
      }
    }
  }

  Invoke-Cell 'an uninstall that failed for good, then this build over it, then its uninstall' {
    $a, $b = New-Pair
    Install-First $a 'stuck-1-a' $p262 $sums[$p262]
    Install-First $b 'stuck-1-b' $p262 $sums[$p262]
    Uninstall $b 'stuck-2-b-out' $p262
    $state = Invoke-TheirMsi $a 'stuck-3-a-stuck' '/x' $p262 ''
    if ($state.Exit -ne 1603 -or $state.Records.Versions) { throw "stuck-3-a-stuck: exited $($state.Exit), registered '$($state.Records.Versions)': this cell proves nothing" }
    $null = Update $a 'stuck-4-this-build' $new $sums[$new]
    Uninstall $a 'stuck-5-out' $new
  }

  Invoke-Cell 'the same with that account''s daemon running' {
    $a, $b = New-Pair
    Install-First $a 'runs-1-a' $p262 $sums[$p262]
    Install-First $b 'runs-1-b' $p262 $sums[$p262]
    $null = Invoke-Person $a 'runs-2-daemon' @'
$c = Join-Path $env:APPDATA 'roomler\roomler\config'; New-Item -ItemType Directory -Force $c | Out-Null; $none = '0' * 24
'server_url = "http://localhost:9"', 'agent_token = "smoke"', "agent_id = `"$none`"", "tenant_id = `"$none`"", 'machine_id = "smoke"', 'machine_name = "smoke"' | Set-Content -Encoding ascii (Join-Path $c 'config.toml')
Start-Process "$env:LOCALAPPDATA\Programs\Roomler\roomlerdw.exe" -ArgumentList 'run', '--supervisor', 'task' -WindowStyle Hidden
Start-Sleep 30
'@
    $folder = "$env:SystemDrive\Users\$($a.Name)\AppData\Local\Programs\Roomler"
    if (@(Get-Daemon).Count -ne 1) { throw "runs-2-daemon: want one daemon, found $(@(Get-Daemon).Count): this cell proves nothing" }
    Uninstall $b 'runs-3-b-out' $p262
    $state = Invoke-TheirMsi $a 'runs-4-a-stuck' '/x' $p262 ''
    if ($state.Exit -ne 1603 -or $state.Records.Versions) { throw "runs-4-a-stuck: exited $($state.Exit), registered '$($state.Records.Versions)': this cell proves nothing" }
    $was = @(Get-Daemon)
    if ($was.Count -ne 1) { throw 'runs-4-a-stuck: the daemon does not run on: docs/installation.md says something else' }
    # #5367 - over the files that Windows Installer has no record of, with the daemon that
    # runs from them: nobody has to stop it first.
    $state = Update $a 'runs-5-this-build' $new $sums[$new]
    Test-NothingAside 'runs-5-this-build' $state
    if ("$($state.Records.Versions)" -ne '0.4.9501') { Add-Wrong "runs-5-this-build: registered '$($state.Records.Versions -join ', ')', want 0.4.9501 alone" }
    if (@(Get-Daemon | Where-Object ProcessId -eq $was[0].ProcessId)) { Add-Wrong 'runs-5-this-build: the old daemon runs on' }
    # The daemon had fetched the desktop app, which is not the package's and stays today (#5356).
    $state = Invoke-TheirMsi $a 'runs-8-out' '/x' $new ''
    if ($state.Names -and -not @($state.Names | Where-Object { $_ -notin 'roomler-desktop.exe', 'roomler-desktop.exe.version' })) { $state.Folder = $false }
    Test-Gone 'runs-8-out' $state
  }

  Invoke-Cell 'three releases with the oldest still registered, a repair, and one uninstall' {
    $one = New-One; $old = Copy-Package $p262
    Install-First $one 'three-1-published' $old $sums[$p262]
    $null = Update-KeepingOlder $one 'three-2-update' $old $new $sums[$new]
    $null = Update $one 'three-3-update' $later $sums[$later]
    $null = Invoke-Person $one 'three-4-damage' 'Remove-Item -LiteralPath "$env:LOCALAPPDATA\Programs\Roomler\roomler.exe", "$env:LOCALAPPDATA\Programs\Roomler\wintun.dll", "$([Environment]::GetFolderPath(''Programs''))\Roomler\Roomler.lnk"'
    $state = Invoke-TheirMsi $one 'three-5-repair' '/f' $later ''
    if ($state.Exit -ne 0) { Add-Wrong "three-5-repair: exited $($state.Exit)" }
    Test-Whole 'three-5-repair' $state $sums[$later]
    Uninstall $one 'three-6-out' $later
  }

  Invoke-Cell 'a published version lives through an update that fails' {
    $one = New-One
    Install-First $one 'fails-1-published' $p262 $sums[$p262]
    $state = Invoke-TheirMsi $one 'fails-2-update' '/i' $fails ''
    if ($state.Exit -ne 1603) { throw "fails-2-update: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'fails-2-update' $state $sums[$p262]
  }
  Invoke-Cell 'this build lives through an update that fails' {
    $one = New-One
    Install-First $one 'fails-3-build' $new $sums[$new]
    $state = Invoke-TheirMsi $one 'fails-4-update' '/i' $fails ''
    if ($state.Exit -ne 1603) { throw "fails-4-update: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'fails-4-update' $state $sums[$new]
    # The failed version stays registered and has the same components, so the uninstall of
    # the next one leaves the files. What is here is what docs/installation.md says of it,
    # "What stays" under #5348: the ways that do not help, and the one by hand.
    $null = Update $one 'fails-5-next' $last $sums[$last]
    $state = Invoke-TheirMsi $one 'fails-6-out' '/x' $last ''
    if ($state.Exit -ne 0 -or -not $state.Folder -or $state.Records.Tasks) { throw "fails-6-out: exit $($state.Exit), folder $($state.Folder), tasks $($state.Records.Tasks): docs/installation.md says something else" }
    $null = Update $one 'fails-7-again' $last $sums[$last]
    $state = Invoke-TheirMsi $one 'fails-8-out' '/x' $last ''
    if ($state.Exit -ne 0 -or -not $state.Folder) { throw "fails-8-out: exit $($state.Exit), folder $($state.Folder): docs/installation.md says something else" }
    $state = Invoke-Person $one 'fails-9-by-hand' @'
$ErrorActionPreference = 'Stop'
Remove-Item -Recurse -Force "$env:LOCALAPPDATA\Programs\Roomler", "$([Environment]::GetFolderPath('Programs'))\Roomler", 'HKCU:\Software\Roomler\Agent'
$left = [Environment]::GetEnvironmentVariable('PATH', 'User') -split ';' | Where-Object { $_ -ne "$env:LOCALAPPDATA\Programs\Roomler\" }
[Environment]::SetEnvironmentVariable('PATH', ($left -join ';'), 'User')
'EXIT 0'
'@
    Test-Gone 'fails-9-by-hand' $state
    $null = Update $one 'fails-10-later' $last $sums[$last]
    $state = Invoke-TheirMsi $one 'fails-11-out' '/x' $last ''
    if ($state.Exit -ne 0 -or -not $state.Folder) { throw "fails-11-out: exit $($state.Exit), folder $($state.Folder): docs/installation.md says something else" }
  }

  # On this script's own account.
  # The device is ephemeral: it removes itself when its daemon is stopped, except in an
  # update. The record of one that the update just before left would answer for the removal.
  function Start-KeepingOlder([string]$label) {
    $old = Copy-Package $p261
    Install-First $me "$label-1-published" $old $sums[$p261]
    Show-Package (Update-KeepingOlder $me "$label-2-update" $old $new $sums[$new])
    $was = Start-Daemon "$label-3" -Ephemeral
    Remove-Item -LiteralPath "$logs\update-attempt" -ErrorAction SilentlyContinue
    $old, $was
  }
  Invoke-Cell 'sweep-old-versions over a running daemon' {
    $old, $was = Start-KeepingOlder 'keeps'
    $state = Invoke-Person $me 'keeps-4-older-out' '& "$env:LOCALAPPDATA\Programs\Roomler\roomlerd.exe" sweep-old-versions; "EXIT $LASTEXITCODE"'
    if ($state.Records.Versions -contains '0.4.261') { throw 'keeps-4-older-out: 0.4.261 is still registered: this cell proves nothing' }
    Test-Whole 'keeps-4-older-out' $state $sums[$new]
    Test-Daemon 'keeps-4-older-out' $was
    $word = Get-LastWord $was
    if ($word -ne 'stays') { Add-Wrong "keeps-4-older-out: want an ephemeral device that stays, its daemon said: $word" }
  }
  Remove-Daemon 'keeps-5-out' $new
  # The control: the published package's own steps, with nothing of this build before them.
  Invoke-Cell 'the older version removed by hand, over a running daemon' {
    $old, $was = Start-KeepingOlder 'hand'
    $state = Invoke-TheirMsi $me 'hand-4-older-out' '/x' $old ''
    Test-Whole 'hand-4-older-out' $state $sums[$new] -NoTask
    $word = Get-LastWord $was
    if ($word -ne 'leaves') { throw "hand-4-older-out: want an ephemeral device that leaves, its daemon said: $word. The cell before proves nothing" }
    if (Get-Daemon) { throw 'hand-4-older-out: a daemon runs, so docs/installation.md says too much' }
  }
  Remove-Daemon 'hand-5-out' $new
  Invoke-Cell 'an uninstall that fails, over a running daemon' {
    Install-First $me 'back-1' $stays $sums[$stays]
    $was = Start-Daemon 'back-2'
    $state = Invoke-TheirMsi $me 'back-3-out-fails' '/x' $stays ''
    if ($state.Exit -ne 1603) { throw "back-3-out-fails: exited $($state.Exit): this cell proves nothing" }
    Test-Whole 'back-3-out-fails' $state $sums[$stays]
    Test-Daemon 'back-3-out-fails' $was
    $null = Update $me 'back-4-update' $later $sums[$later]
  }
  Remove-Daemon 'back-5-out' $later
  foreach ($from in $p262, $new) {
    $to = if ($from -eq $new) { $later } else { $new }
    $name = "daemon-$([IO.Path]::GetFileNameWithoutExtension($from))"
    Invoke-Cell "an update from $([IO.Path]::GetFileName($from)) over a running daemon" {
      Install-First $me "$name-1" $from $sums[$from]
      $old = Start-Daemon "$name-2"
      $state = Invoke-TheirMsi $me "$name-3-update" '/i' $to ''
      if ($state.Exit -ne 0) { Add-Wrong "$name-3-update: exited $($state.Exit)" }
      Test-Whole "$name-3-update" $state $sums[$to]
      Test-Daemon "$name-3-update" $old
    }
    Invoke-Cell "an update of $([IO.Path]::GetFileName($to)) that fails, over a running daemon" {
      $old = @(Get-Daemon)[0]
      if (-not $old) { $old = Start-Daemon "$name-4" }
      $state = Invoke-TheirMsi $me "$name-5-fails" '/i' $fails ''
      if ($state.Exit -ne 1603) { throw "$name-5-fails: exited $($state.Exit): this cell proves nothing" }
      Test-Whole "$name-5-fails" $state $sums[$to]
      Test-Daemon "$name-5-fails" $old
    }
    Remove-Daemon "$name-6-out" $to
  }
} finally {
  Restore-UserInstalls $policyWas
}
Complete-Cells 'an account''s uninstall takes its own package whole, whoever else has it and whatever older version is still registered'
