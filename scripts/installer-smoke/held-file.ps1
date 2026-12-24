# #5122 - somebody else's program has roomlerd.exe open, sharing read only, while
# the per-Machine product is updated, repaired or removed. Restart Manager no longer
# ends it, so the update has to live with it: wait for a short hold, take one that
# lasts as a 3010, not repeat it at every check, and finish by itself afterwards.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
# #5132 - somebody without administrator rights, as the person is whom the desktop app
# and the worker of an attended install run as. The account lives as long as the runner.
$person = [pscredential]::new('smoke-person', (ConvertTo-SecureString "Aa1!$([guid]::NewGuid())" -AsPlainText -Force))
$personDir = Join-Path $env:SystemDrive 'smoke-person'
function New-Person {
  $user = ([ADSI]"WinNT://$env:COMPUTERNAME,computer").Create('User', $person.UserName)
  $user.SetPassword($person.GetNetworkCredential().Password)
  $user.SetInfo()
  $users = ([Security.Principal.SecurityIdentifier]'S-1-5-32-545').Translate([Security.Principal.NTAccount]).Value.Split('\')[-1]
  ([ADSI]"WinNT://$env:COMPUTERNAME/$users,group").Add($user.Path)
  New-Item -ItemType Directory -Path $personDir -Force | Out-Null
  & icacls.exe $personDir /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "icacls exited $LASTEXITCODE" }
  # The first process makes the profile, and only then its folder is known.
  $p = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList '/c exit' -Credential $person -LoadUserProfile -WorkingDirectory $personDir -WindowStyle Hidden -PassThru
  if (-not $p.WaitForExit(120000)) { throw 'the first process of the new account had not ended after 120 s' }
  $sid = ([Security.Principal.NTAccount]"$env:COMPUTERNAME\$($person.UserName)").Translate([Security.Principal.SecurityIdentifier]).Value
  $script:personHome = (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid").ProfileImagePath
  if (-not $script:personHome) { throw 'the new account has no profile' }
  Write-Host "the new account's profile: $script:personHome"
}
# What `roomlerd $arguments` says to that person, with this job's feed.
function Invoke-AsPerson([string]$label, [string]$arguments) {
  $out = Join-Path $personDir "$label.txt"
  $script = Join-Path $personDir "$label.cmd"
  # Start-Process hands on this job's variables, and Windows finds a person's folders by
  # USERPROFILE: without the person's own, roomlerd ends before it looks at anything.
  $own = "@set USERPROFILE=$script:personHome", "@set APPDATA=$script:personHome\AppData\Roaming", "@set LOCALAPPDATA=$script:personHome\AppData\Local", "@set TEMP=$personDir", "@set TMP=$personDir"
  $own + "@set ROOMLERD_UPDATE_URL=$feed/releases", "@`"$exe`" $arguments > `"$out`" 2>&1", '@exit /b %ERRORLEVEL%' | Set-Content -LiteralPath $script -Encoding ascii
  $p = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList "/c `"$script`"" -Credential $person -LoadUserProfile -WorkingDirectory $personDir -WindowStyle Hidden -PassThru
  $null = $p.Handle
  if (-not $p.WaitForExit(120000)) { $p.Kill($true); throw "${label}: roomlerd $arguments had not ended after 120 s" }
  $said = @(Get-Content -LiteralPath $out -ErrorAction SilentlyContinue)
  $said | ForEach-Object { Write-Host "${label}: $_" }
  Write-Host "${label}: exit $($p.ExitCode)"
  $said -join ' '
}
# The line of an MSI log that says that the package holds a restart back.
function Get-HeldBack([string]$label) { @(Select-String -LiteralPath (Join-Path $logDir "$label.log") -Pattern "Adding REBOOT property\. Its value is 'ReallySuppress'" | ForEach-Object { $_.Line.Trim() })[0] }
$u1 = New-Release '0.4.9101' 'u1.msi'
$u2 = New-Release '0.4.9102' 'u2.msi'
$u3 = New-Release '0.4.9103' 'u3.msi'
$u4 = New-Release '0.4.9104' 'u4.msi'
$u5 = New-Release '0.4.9105' 'u5.msi'
$u6 = New-Release '0.4.9106' 'u6-own.msi'
Invoke-Msi '/i' $u1 (Join-Path $logDir 'held-0-first.log') ''
Assert-Mode 'held-0-first' $false '0.4.9101'
'OUR_EXE_HASH=' + (Get-FileHash -LiteralPath $exe).Hash | Out-File -FilePath $env:GITHUB_ENV -Append
Publish-Release $u3 '0.4.9103'
$server = Start-Process python -ArgumentList "`"$(Join-Path $env:RUNNER_TEMP 'smoke-feed.py')`"", "$port", "`"$feedDir`"" -PassThru -WindowStyle Hidden
try {
  foreach ($i in 1..40) {
    try { $null = Invoke-WebRequest "$feed/releases" -TimeoutSec 5; break } catch { if ($i -eq 40) { throw "the feed does not answer: $($_.Exception.Message)" }; Start-Sleep -Milliseconds 500 }
  }

  # 1. A program that lets go soon after the service has stopped, as a scan does.
  $was = Get-FileId
  $since = [DateTime]::UtcNow
  $h = Start-Holder 'held-1' 4
  $exit = Invoke-Run 'held-1-short' "/i `"$u2`" /qn /norestart"
  Stop-Holder $h
  Assert-Mode 'held-1-short' $false '0.4.9102'
  $onto = @(Get-Onto)
  $answer = @(Get-InstallerLog $since 'stopped for the upgrade')
  $answer | ForEach-Object { Write-Host "held-1-short: $_" }
  Write-Host "held-1-short: msiexec exit $exit; roomlerd.exe $(if ((Get-FileId) -ne $was) { 'replaced' } else { 'as it was' }); pending onto it: $($onto.Count)"
  if ($exit -ne 0) { Add-Wrong "held-1-short: a hold of 4 s ended the upgrade $exit, want 0" }
  if ((Get-FileId) -eq $was) { Add-Wrong 'held-1-short: the old roomlerd.exe is still at the path' }
  if ($onto) { Add-Wrong "held-1-short: pending for the boot: $($onto -join '; ')" }

  # What the wait costs where nothing is held: the time of the step, twice.
  # The second as `/passive`, which needs no restart here and must hold one back.
  $free = 0
  foreach ($n in 1, 2) {
    $since = [DateTime]::UtcNow
    if ((Invoke-Run "held-cost-$n" "/i `"$u2`" $(if ($n -eq 1) { '/qn /norestart' } else { '/passive' })") -ne 0) { Add-Wrong "held-cost-${n}: a reinstall with nothing held did not end 0" }
    if ($n -eq 2 -and -not (Get-HeldBack 'held-cost-2')) { Add-Wrong 'held-cost-2: a /passive run that names no REBOOT would restart Windows by itself' }
    foreach ($look in Get-InstallerLog $since 'the wait is over') {
      Write-Host "held-cost-${n}: $look"
      if ($look -notmatch 'held=\[\].* took_ms=(\d+)') { continue }
      $free++
      if ([int]$Matches[1] -gt 1000) { Add-Wrong "held-cost-${n}: nothing was held, and the look took $($Matches[1]) ms" }
    }
  }
  # Once can be a scan of the runner's own; both times is a wait in every update.
  if (-not $free) { Add-Wrong 'held-cost: neither run says that nothing was held' }

  # 2. The updater, and a program that holds the file through the whole update.
  #    This build is older than every release here, so its updater sees one at
  #    each check, as a device does whose roomlerd.exe was not replaced.
  $h = Start-Holder 'held-2'
  $r = Invoke-Update 'held-2-update'
  if (-not $r.Started -or $r.Record.installer_exit_code -ne 3010 -or $r.NewFile -or -not @(Get-Onto)) { throw 'held-2-update: want an install that ends 3010 with the old file in place and a replacement pending, or the next cells prove nothing' }
  Assert-Mode 'held-2-update' $false '0.4.9103'
  # Written by the install of 0.4.9103, so it is that product's own roomlerd.exe.
  $own = @(Get-Onto | ForEach-Object { Split-Path -Leaf (($_ -split ' -> ')[0]) })
  $boot = Get-AfterBoot
  Write-Host "held-2-update: the boot would leave $boot; the installed product's own copy: $($own -join ', ')"
  if ($own.Count -ne 1 -or $boot -ne $own[0]) { Add-Wrong "held-2-update: the boot would leave $boot, want the installed product's own copy" }
  # #5133 - and the service's own looks leave that pair as it is: the device waits for it.
  $was = @(Get-Pending)
  Restart-Host 'held-2-update'
  if ((@(Get-Pending) -join '|') -ne ($was -join '|')) { Add-Wrong "held-2-update: the service changed what waits for the boot from $($was -join '; ') to $(@(Get-Pending) -join '; ')" }

  # 3. The next check, 4 h later on a device, and the program is still there.
  $r = Invoke-Update 'held-3-next-check'
  if ($r.Started) { Add-Wrong 'held-3-next-check: the update was repeated over the held file' }
  if ($r.Stops -or $r.NewProcess) { Add-Wrong 'held-3-next-check: the service was stopped' }
  if ($r.Record.note -notmatch 'another program') { Add-Wrong "held-3-next-check: the record does not say what it waits for: $($r.Record.note)" }

  # #5132 - and it is said as what it is: that release is installed, and a restart of
  # Windows puts the file in. No failed check, and no update on offer. Windows refuses a
  # person without administrator rights the look at the file, which used to read as
  # "nobody holds it": the desktop app offered the update at every check, and its button
  # took the device offline for nothing.
  $waits = 'Staying on [\d.]+: 0\.4\.9103 is installed, but roomlerd\.exe is still .*restart of Windows'
  if ($r.Said -notmatch $waits) { Add-Wrong "held-3-next-check: self-update does not say that the release waits for a restart: $($r.Said)" }
  New-Person
  $was = @{ Id = Get-FileId; Pid = Get-ServicePid }
  $said = Invoke-AsPerson 'held-3-a-person-checks' 'self-update --check-only'
  if ($said -notmatch $waits) { Add-Wrong "held-3-a-person-checks: a check does not say that the release waits for a restart: $said" }
  else {
    # Only then: where the check still offers it, this would ask for administrator rights.
    $said = Invoke-AsPerson 'held-3-a-person-updates' 'self-update'
    if ($said -notmatch $waits -or $said -match 'Spawning') { Add-Wrong "held-3-a-person-updates: self-update does not leave the release to a restart: $said" }
  }
  if ((Get-ServicePid) -ne $was.Pid -or (Get-FileId) -ne $was.Id) { Add-Wrong 'held-3-a-person: the service was stopped, or the file replaced' }

  # And with a service that answers. So far none did: no device is enrolled here, so no
  # daemon ran, and that person could only say that the file "was in use". Now one runs
  # as the service, with a made-up enrollment that reaches no server. It can look at the
  # file, and the person says what it answered. It is set to not update itself, so
  # nothing but the restart is promised.
  $cfg = "$env:ProgramData\roomler\roomler\config.toml"
  if (Test-Path -LiteralPath $cfg) { throw "held-3-a-service-answers: $cfg is there already" }
  Wait-NoInstall 'held-3-a-service-answers'
  Stop-Service -Name Roomler -Force
  try {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $cfg) | Out-Null
    'server_url = "http://127.0.0.1:9"', 'agent_token = "none"', 'agent_id = "000000000000000000000001"', 'tenant_id = "000000000000000000000002"', 'machine_id = "smoke"', 'machine_name = "smoke"', 'auto_update = false' | Set-Content -LiteralPath $cfg -Encoding ascii
    & $exe enable-system-context --no-restart | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "enable-system-context exited $LASTEXITCODE" }
    Start-Service -Name Roomler
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (-not (@([IO.Directory]::GetFiles('\\.\pipe\')) -contains '\\.\pipe\roomler')) {
      if ($clock.Elapsed.TotalSeconds -gt 90) { throw 'held-3-a-service-answers: no daemon had its pipe after 90 s, so this cell proves nothing' }
      Start-Sleep -Milliseconds 500
    }
    Write-Host ("held-3-a-service-answers: the daemon's pipe is there after {0:n1} s" -f $clock.Elapsed.TotalSeconds)
    $said = Invoke-AsPerson 'held-3-a-service-answers' 'self-update --check-only'
    if ($said -match 'did not say whether') { Add-Wrong "held-3-a-service-answers: the service did not answer: $said" }
    if ($said -notmatch $waits -or $said -notmatch 'another program has the file open') { Add-Wrong "held-3-a-service-answers: the person is not told what the service sees: $said" }
    if ($said -match 'at the first check|at an update check') { Add-Wrong "held-3-a-service-answers: a check is promised on a device that does not update itself: $said" }
  } finally {
    Stop-Service -Name Roomler -Force
    Remove-Item -Path "$cfg*" -Force
    & $exe disable-system-context --no-restart | Out-Host
    Start-Service -Name Roomler
  }

  # 4. The program is gone: the same release goes in to the end, without a restart.
  Stop-Holder $h
  Wait-LetGo 'held-4-let-go'
  $r = Invoke-Update 'held-4-let-go'
  if (-not $r.Started) { Add-Wrong "held-4-let-go: the update was not finished; roomlerd.exe is open now by: $(Get-OpenBy)" }
  if (-not $r.NewFile) { Add-Wrong 'held-4-let-go: the old roomlerd.exe is still at the path' }
  if (-not $r.NewProcess -or (Get-ServiceFile 'held-4-let-go') -ne 'roomlerd.exe') { Add-Wrong 'held-4-let-go: the service does not run the file at the path' }
  # Where somebody of the runner's has the old file open at the moment it is replaced,
  # Windows Installer moves it aside, puts the new one there and ends 3010 for that alone.
  # A device can have that. It passes only where our own action found nobody at our files,
  # so it was none of ours, with the new file in place, and with nothing more in the install
  # folder waiting for the boot than after an exit of 0, the delete of the held update's copy.
  if ($r.Started -and $r.Record.installer_exit_code -ne 0) {
    $log = @(Get-Content -LiteralPath (Join-Path $logDir 'held-4-let-go.log') -ErrorAction SilentlyContinue)
    $at = [array]::FindIndex([string[]]$log, [Predicate[string]]{ $args[0] -match 'Executing op: FileCopy\(SourceName=roomlerd\.exe,' })
    $aside = $at -ge 0 -and @($log[$at..($log.Count - 1)] -match 'roomlerd\.exe is being held in use').Count -and @($log -match "Adding ReplacedInUseFiles property\. Its value is '1'").Count
    $nobody = @($log -match 'roomler_msi_ca: stop: (the service is stopped.*nobody has a file of ours open|no file of ours is in use)').Count -eq 1
    $waits = @(Get-Pending)
    $copyAlone = $own.Count -eq 1 -and $waits.Count -eq 1 -and $waits[0] -like "*\$($own[0]) -> (delete)"
    if ($r.Record.installer_exit_code -eq 3010 -and $aside -and $nobody -and $r.NewFile -and $copyAlone) {
      Write-Host '::notice title=#5122, a held file::held-4-let-go: msiexec exited 3010 and not 0, because somebody had the old roomlerd.exe open as it was replaced. The new one is in place, and in the install folder only the delete of the copy waits for the boot, as after an exit of 0'
      $log[$at..($log.Count - 1)] -match 'Executing op: FileCopy\(SourceName=roomlerd\.exe,|held in use' | ForEach-Object { Write-Host "held-4-let-go: $_" }
      $log -match 'roomler_msi_ca: stop:' | ForEach-Object { Write-Host "held-4-let-go: who was at our files before: $_" }
    } else { Add-Wrong "held-4-let-go: msiexec exited $($r.Record.installer_exit_code), want 0" }
  }
  Assert-Mode 'held-4-let-go' $false '0.4.9103'
  # #5133 - what the held update left for the boot has done its work: the file at the
  # path is that copy, byte for byte. Were its delete still there, a boot after
  # somebody had removed the copy would leave no roomlerd.exe.
  $boot = Get-AfterBoot
  $without = Get-AfterBootWithout $own
  Get-Pending | ForEach-Object { Write-Host "held-4-let-go: pending: $_" }
  Write-Host "held-4-let-go: the boot would leave $boot, and without the copy $without"
  if ($boot -ne 'the file at the path') { Add-Wrong "held-4-let-go: the boot would leave $boot at the path, want what the finishing run put there" }
  if ($without -ne 'the file at the path') { Add-Wrong "held-4-let-go: with the copy removed the boot would leave $without" }
  if (Get-Deletes) { Add-Wrong "held-4-let-go: a delete of roomlerd.exe still waits for the boot: $(@(Get-Deletes) -join '; ')" }

  # 5. And if that had not helped: not again within a day. The version this binary
  #    reports never becomes the release's, so here it always "had not helped".
  $r = Invoke-Update 'held-5-at-once-again'
  if ($r.Started -or $r.Stops -or $r.NewProcess) { Add-Wrong 'held-5-at-once-again: the update was tried again within the day' }

  # 6. The next release goes in as ever.
  $exit = Invoke-Run 'held-6-next-release' "/i `"$u4`" /qn /norestart"
  Assert-Mode 'held-6-next-release' $false '0.4.9104'
  if ($exit -ne 0 -or @(Get-Onto)) { Add-Wrong "held-6-next-release: exit $exit, pending onto roomlerd.exe: $(@(Get-Onto) -join '; ')" }

  # 7. `/passive` restarts Windows without a word where it needs to, like `/qn`
  #    (Microsoft: `/qb!-` with REBOOTPROMPT=S), and a repair does not even hand the
  #    package that REBOOTPROMPT. First with nothing held, which can need no restart;
  #    under a hold only once the log shows that it is held back.
  $exit = Invoke-Run 'held-7-passive' "/fa `"$u4`" /passive"
  $held = Get-HeldBack 'held-7-passive'
  Write-Host "held-7-passive: exit $exit; REBOOT: $(if ($held) { $held } else { 'not set by the package' })"
  if (-not $held) { Add-Wrong 'held-7-passive: a /passive run that names no REBOOT would restart Windows by itself' }
  else {
    $h = Start-Holder 'held-7'
    $exit = Invoke-Run 'held-7-passive-held' "/fa `"$u4`" /passive"
    Stop-Holder $h
    Write-Host "held-7-passive-held: exit $exit, and Windows is still up"
    if ($exit -ne 3010) { Add-Wrong "held-7-passive-held: exit $exit, want 3010" }
    # #5133 - a repair over a held file leaves a pair of its own, and it stays: this
    # run did not put the file there. The service leaves it alone as well.
    $copy = @(Get-Onto | ForEach-Object { Split-Path -Leaf (($_ -split ' -> ')[0]) })
    $was = @(Get-Pending)
    $boot = Get-AfterBoot
    Write-Host "held-7-passive-held: the boot would leave $boot; the repair's own copy: $($copy -join ', ')"
    if ($copy.Count -ne 1 -or $boot -ne $copy[0]) { Add-Wrong "held-7-passive-held: the boot would leave $boot, want the repair's own copy" }
    Restart-Host 'held-7-passive-held'
    if ((@(Get-Pending) -join '|') -ne ($was -join '|')) { Add-Wrong "held-7-passive-held: the service changed what waits for the boot from $($was -join '; ') to $(@(Get-Pending) -join '; ')" }
    # And the copy removed while it waits: its delete goes, or the boot leaves nothing.
    # The host looks as it STARTS: here the copy goes while no host is there to see it.
    Wait-NoInstall 'held-7-copy-removed-start'
    Stop-Service -Name Roomler -Force
    foreach ($name in $copy) { Remove-Item -LiteralPath (Join-Path $folder $name) -Force }
    $boot = Get-AfterBoot
    Write-Host "held-7-copy-removed-start: with the service stopped the boot would leave $boot"
    if ($boot -ne 'no file' -or @(Get-Deletes).Count -eq 0) { Add-Wrong "held-7-copy-removed-start: the boot would leave $boot before the service starts, so this cell proves nothing" }
    Start-Service -Name Roomler
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.Elapsed.TotalSeconds -lt 90 -and (Get-Deletes)) { Start-Sleep -Milliseconds 250 }
    $boot = Get-AfterBoot
    Get-Pending | ForEach-Object { Write-Host "held-7-copy-removed-start: pending: $_" }
    Write-Host ("held-7-copy-removed-start: {0:n1} s after the start of the service the boot would leave {1}" -f $clock.Elapsed.TotalSeconds, $boot)
    if ($boot -ne 'the file at the path') { Add-Wrong "held-7-copy-removed-start: the copy is gone, and the boot would leave $boot" }
    # And as it STOPS, which is its last look before a restart of Windows: another
    # repair's pair, whose copy goes while the host runs, read with the service stopped.
    # That repair takes out the rename the first one left, whose copy is gone.
    $h = Start-Holder 'held-7-again'
    $exit = Invoke-Run 'held-7-passive-again' "/fa `"$u4`" /passive"
    Stop-Holder $h
    $copy = @(Get-Onto | ForEach-Object { Split-Path -Leaf (($_ -split ' -> ')[0]) })
    $boot = Get-AfterBoot
    Write-Host "held-7-passive-again: exit $exit; the boot would leave $boot; onto roomlerd.exe: $($copy -join ', ')"
    if ($exit -ne 3010 -or $copy.Count -ne 1 -or $boot -ne $copy[0]) { Add-Wrong "held-7-passive-again: exit $exit, and the boot would leave $boot out of $($copy -join ', '), want 3010 and this repair's own copy alone" }
    Wait-NoInstall 'held-7-copy-removed'
    foreach ($name in $copy) { Remove-Item -LiteralPath (Join-Path $folder $name) -Force -ErrorAction SilentlyContinue }
    $boot = Get-AfterBoot
    Write-Host "held-7-copy-removed: with the service running the boot would leave $boot"
    if ($boot -ne 'no file') { Add-Wrong "held-7-copy-removed: the boot would leave $boot before the service stops, so this cell proves nothing" }
    Stop-Service -Name Roomler -Force
    $boot = Get-AfterBoot
    Get-Pending | ForEach-Object { Write-Host "held-7-copy-removed: pending: $_" }
    Write-Host "held-7-copy-removed: with the service stopped again the boot would leave $boot"
    if ($boot -ne 'the file at the path') { Add-Wrong "held-7-copy-removed: the copy is gone, and the boot would leave $boot" }
    Start-Service -Name Roomler
  }
  Assert-Mode 'held-7-passive' $false '0.4.9104'

  # 8. The served script, in the shell the field runs it in, over a held file.
  function Invoke-Script([string]$label, [string]$arguments) {
    $base = Join-Path $logDir $label
    $ended = ''
    try { Invoke-Installer -Label "${label}: install.ps1 $arguments" -FilePath 'powershell.exe' -NoAnnotation -Tail 0 -Output $base -Arguments "-NoProfile -ExecutionPolicy Bypass -File scripts\install.ps1 $arguments" }
    catch { $ended = $_.Exception.Message }
    $text = @("$base.out.log", "$base.err.log" | Where-Object { Test-Path -LiteralPath $_ } | ForEach-Object { Get-Content -LiteralPath $_ })
    $text | ForEach-Object { Write-Host "  install.ps1 | $_" }
    [pscustomobject]@{ Ended = $ended; Text = $text -join "`n" }
  }
  Publish-Release $u5 '0.4.9105'
  $h = Start-Holder 'held-8'
  $r = Invoke-Script 'held-8-script' "-Role daemon-machine -Server $feed -SkipDesktop -NoEnroll"
  Stop-Holder $h
  Assert-Mode 'held-8-script' $false '0.4.9105'
  if ($r.Ended) { Add-Wrong "held-8-script: the script stopped at an install that went in: $($r.Ended)" }
  if ($r.Text -notmatch '(?i)restart Windows') { Add-Wrong 'held-8-script: the script does not say that Windows needs a restart' }
  # The same again, which is what a person tries first. Nothing holds the file now,
  # and msiexec replaces nothing and ends 0: the script says so, and that Windows
  # needs a restart, also where the enrollment after it fails.
  $was = Get-FileId
  $r = Invoke-Script 'held-8-again' "-Role daemon-machine -Server $feed -SkipDesktop -Token not-a-token"
  if ((Get-FileId) -ne $was) { Add-Wrong 'held-8-again: the file was replaced, so this cell proves nothing' }
  if (-not $r.Ended -or $r.Text -notmatch 'enrollment failed') { Add-Wrong 'held-8-again: the enrollment did not fail, so this cell proves nothing' }
  if ($r.Text -notmatch 'replaced nothing') { Add-Wrong 'held-8-again: the script does not say that it replaced nothing' }
  if ($r.Text -notmatch '(?i)restart Windows') { Add-Wrong 'held-8-again: the script does not say that Windows needs a restart' }
  # And where roomlerd.exe is the release's own, it has nothing to say: not after an
  # install that put it there, and not after the same again. The name says the version
  # that roomlerd.exe prints, as a release's does. Another package than $u5, because
  # Windows Installer refuses an installed one that comes under another file name.
  Publish-Release $u6 (("$(& $exe --version)") -replace '^.*\s', '')
  foreach ($label in 'held-8-own', 'held-8-own-again') {
    $r = Invoke-Script $label "-Role daemon-machine -Server $feed -SkipDesktop -NoEnroll"
    if ($r.Ended -or $r.Text -match '(?i)replaced nothing|restart Windows') { Add-Wrong "${label}: a complete install is said to need something: $($r.Ended)" }
  }
  Assert-Mode 'held-8-own' $false '0.4.9106'
  $h = Start-Holder 'held-9'
  $r = Invoke-Script 'held-9-script-uninstall' '-Uninstall'
  Stop-Holder $h
  if (Get-Service Roomler -ErrorAction SilentlyContinue) { throw 'held-9-script-uninstall: the service is still there' }
  if ($r.Ended -or $r.Text -match 'msiexec /x exited' -or $r.Text -notmatch '(?i)restart Windows') { Add-Wrong 'held-9-script-uninstall: an uninstall that worked and needs a restart is not said as that' }
} finally {
  Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
}
if ($wrong) { throw "#5122: $($wrong -join ' | ')" }
Write-Host 'OK: a held file costs one restart of the service, and the update finishes once it is let go'
