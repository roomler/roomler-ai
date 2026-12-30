# #5216 - a restart is asked for only where a file waits for one. Windows Installer notes
# that Windows has to restart as it leaves the old roomlerd.exe to the next boot, and our
# later step takes that delete out again. The note stayed: a start with windows asked the
# person for a restart, and a silent one ended 3010, over a file that somebody had open
# for a moment. DropNeedlessRestart takes the note back, and only then.
# Red and green are the same package, without and with that one step. Every reason of the
# step's to leave the note has a cell too: a file of ours that waits, a file that was moved
# aside, another program's entry, a list that cannot be read and a REBOOT=Force.
# Runs on a throwaway Windows runner, as an administrator.
. "$PSScriptRoot\held-common.ps1"
. "$PSScriptRoot\chance-3010.ps1"
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#5216, a restart nobody needs::$what" }

Add-Type -Namespace Smoke -Name AtBoot -MemberDefinition '[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern bool MoveFileExW(string from, string to, uint how);'
$steps = "$env:ProgramData\roomler\roomler\service-logs"
. "$PSScriptRoot\asked-common.ps1"
$n = 0
# The next release, with or without the one step this is about.
function New-Next([switch]$Without) {
  $script:n++
  $script:version = "0.4.93$('{0:d2}' -f $script:n)"
  $path = New-Release $script:version "asked-$script:n.msi"
  if ($Without) { Edit-Msi $path @("UPDATE ``InstallExecuteSequence`` SET ``Condition``='0' WHERE ``Action``='DropNeedlessRestart'") }
  $path
}
# The case itself: the delete of roomlerd.exe was left to the boot and our step took it out
# again. A hold that came too late made no such run, and neither did one where a file that
# Windows Installer had moved aside waits as well: then a restart stays asked for, rightly.
# Those are made again, six times in all.
#   -First   runs before each try
#   -Also    what else comes about in that moment (the helper)
#   -Stays   something else keeps the restart asked for, and our step says that instead
#   -Leaves  how many new entries the run leaves for the boot, none of them for roomlerd.exe
$missed = 0
function Invoke-Moment([string]$label, [string]$ui, [switch]$Without, [switch]$Stays, [string]$Also = '', [int]$Leaves = 0, [scriptblock]$First = {}) {
  while ($true) {
    & $First | Out-Host
    $r = Invoke-Asked "$label$(if ($script:missed) { "-again-$script:missed" })" "/i `"$(New-Next -Without:$Without)`" $ui".Trim() 'moment' $Also
    if ($r.Left -and $r.Dropped -and -not $r.Aside) { break }
    $script:missed++
    Write-Host "::notice title=#5216, a cell made again::$($r.Label): left to the boot: $($r.Left); taken out again: $($r.Dropped); moved aside: $($r.Aside -join ', '); exit $($r.Exit)"
    if ($r.Aside -and ($r.Exit -ne 0) -and -not ($r.Step -match 'files? waits? for the next start')) { if (-not $Without -and -not $Stays) { Add-Wrong "$($r.Label): a file was moved aside, and our step does not say that it waits: $($r.Step -join ' | ')" } }
    if ($script:missed -gt 6) { throw "${label}: the case did not come about, so this cell proves nothing" }
  }
  Assert-Mode $r.Label $false $script:version
  if ((Get-ServiceFile $r.Label) -ne 'roomlerd.exe') { Add-Wrong "$($r.Label): the service does not run the file at the path" }
  if ((Get-AfterBoot) -ne 'the file at the path' -or $r.New.Count -ne $Leaves) { Add-Wrong "$($r.Label): after a file that was open for a moment $($r.New.Count) more entries wait for the boot, want ${Leaves}: $($r.New -join '; ')" }
  $r
}

$boot = (Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 60).LastBootUpTime
$bootKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
$second = 'PendingFileRenameOperations2'
$asFound = @{}
foreach ($name in 'PendingFileRenameOperations', $second) { $asFound[$name] = (Get-Item $bootKey).GetValue($name) }
function Restore-List([string]$name) {
  if ($null -ne $asFound[$name]) { Set-ItemProperty -LiteralPath $bootKey -Name $name -Value ([string[]]$asFound[$name]) -Type MultiString }
  else { Remove-ItemProperty -LiteralPath $bootKey -Name $name -ErrorAction SilentlyContinue }
}
Invoke-Msi '/i' (New-Next) (Join-Path $logDir 'asked-0-first.log') ''
Assert-Mode 'asked-0-first' $false $version
# A restart that another product waits for, pending all through: neither hidden nor claimed.
$theirs = Join-Path $env:RUNNER_TEMP 'another-product.tmp'
Set-Content -LiteralPath $theirs -Value 'theirs'
# PowerShell hands a plain $null over as an empty name.
if (-not [Smoke.AtBoot]::MoveFileExW($theirs, [NullString]::Value, 4)) { throw "the other product's delete could not be left to the boot: error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }

# 1. Nothing held: no question, as ever, though another product's restart is pending.
$r = Invoke-Asked 'asked-1-nothing-held' "/i `"$(New-Next)`""
if ($r.Exit -ne 0 -or $r.Asked -or ($r.Step -join ' | ') -ne 'restart: Windows Installer asks for no restart') { Add-Wrong "asked-1-nothing-held: exit $($r.Exit), asked $($r.Asked.Count), want 0, none and our step's line for it" }
Assert-Mode 'asked-1-nothing-held' $false $version

# 2. Open for a moment. Without the step a start with windows asks and a silent one ends
#    3010; with it neither. Every way of starting the package that a person or a tool has.
# Beside the first one runs the trace that the other job keeps for a case nobody made (its
# third question: who had the file open). Here the answer is known, so it is checked.
Start-FileTrace
try { $r = Invoke-Moment 'asked-2-without-windows' '' -Without }
finally { if ($traced) { & logman.exe stop 'NT Kernel Logger' -ets | Out-Null; $global:LASTEXITCODE = 0 } }
if ($traced) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $who = @(Get-WhoOpened $traceFile)
  Write-Host "the trace says who opened roomlerd.exe ($([int]$clock.Elapsed.TotalSeconds) s): $($who -join ', ')"
  if (-not ($who -like 'smoke-asked.exe (*')) { Add-Wrong 'the trace beside the run does not say that smoke-asked.exe opened roomlerd.exe' }
  Remove-Item -LiteralPath $traceFile -Force
}
if ($r.Exit -ne 3010 -or $r.Asked.Count -ne 1 -or $r.Asked[0] -notmatch $question) { throw "asked-2-without-windows: exit $($r.Exit), asked: $($r.Asked -join ' | '): without the step the question is not there, so the cells below prove nothing" }
$r = Invoke-Moment 'asked-2-without-silent' '/qn' -Without
if ($r.Exit -ne 3010) { throw "asked-2-without-silent: exit $($r.Exit), want 3010, or the cells below prove nothing" }
$i = 0
foreach ($ui in '', '/qb', '', '/qn', '/passive') {
  $i++
  $r = Invoke-Moment "asked-3-moment-$i" $ui
  if ($r.Exit -ne 0 -or $r.Asked) { Add-Wrong "$($r.Label) ($(if ($ui) { $ui } else { 'windows' })): exit $($r.Exit), asked: $($r.Asked -join ' | '); want 0 and no question" }
  if (($r.Step -join ' | ') -ne $gone) { Add-Wrong "$($r.Label): our step says '$($r.Step -join ' | ')', want '$gone'" }
}
# The same moment, and something else that keeps the restart asked for although no file of
# ours waits: the step sees it, says it, and leaves the note.
#   Another program leaves two files to the boot in those seconds, one in each list.
$came = Join-Path $env:RUNNER_TEMP 'came-meanwhile.tmp'
Set-Content -LiteralPath $came -Value 'theirs'
$r = Invoke-Moment 'asked-3-came' '/qn' -Stays -Also "came `"$came`"" -Leaves 2 -First { Restore-List $second }
if (@($r.New | Where-Object { $_ -like "*$came -> (delete)" -or $_ -like "*$came.2 -> (delete)" }).Count -ne 2) { throw "asked-3-came: the other program's two files were not left to the boot, so this cell proves nothing" }
$want = "restart: 2 files wait for the next start (2 of another program's): Windows asks, and a run without questions ends 3010"
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), our step says '$($r.Step -join ' | ')'; want 3010 and '$want'" }
#   The second list turns into something that is no list, which is the one entry Get-AllPending finds.
$r = Invoke-Moment 'asked-3-unread' '/qn' -Stays -Also 'unread' -Leaves 1 -First { Restore-List $second }
Restore-List $second
$want = "restart: ${second}: it is of type 1 | restart: what waits for the next start is not known: the restart stays asked for"
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), our step says '$($r.Step -join ' | ')'; want 3010 and '$want'" }
#   The command line wants a restart in any case (msiexec's /forcerestart). With windows alone:
#   there Windows Installer asks, and without them it restarts this runner by itself
#   (https://learn.microsoft.com/windows/win32/msi/reboot).
$r = Invoke-Moment 'asked-3-forced' 'REBOOT=Force' -Stays
$want = 'restart: the command line asks for a restart: it stays asked for'
if ($r.Exit -ne 3010 -or -not $r.Asked -or @($r.Asked -notmatch $question) -or ($r.Step -join ' | ') -ne $want) { Add-Wrong "$($r.Label): exit $($r.Exit), asked: $($r.Asked -join ' | '), our step says '$($r.Step -join ' | ')'; want 3010, the question and '$want'" }

# 3. Held to the end: the new file waits for the boot, and Windows says so in its own words.
function Invoke-Held([string]$name, [string]$ui) {
  do {
    $label = "$name$(if ($script:missed) { "-again-$script:missed" })"
    $r = Invoke-Asked $label "/i `"$(New-Next)`" $ui".Trim() 'end'
    Assert-Mode $label $false $script:version
    $own = @($r.New | Where-Object { $_ -like "* -> *$exe" } | ForEach-Object { Split-Path -Leaf (($_ -split ' -> ')[0]) })
  } while (-not ($r.Left -and $own.Count -eq 1) -and ++$script:missed -le 6)
  $boots = Get-AfterBoot
  Write-Host "${label}: the boot would leave $boots; this install's own copy: $($own -join ', ')"
  if (-not $r.Left -or $own.Count -ne 1) { throw "${label}: the file was not held to the end, so this cell proves nothing" }
  if ($boots -ne $own[0]) { Add-Wrong "${label}: the boot would leave $boots, want this install's own copy" }
  if ($r.Exit -ne 3010) { Add-Wrong "${label}: exit $($r.Exit), want 3010" }
  if ($ui -ne '/qn' -and ($r.Asked.Count -ne 1 -or $r.Asked[0] -notmatch $question)) { Add-Wrong "${label}: a restart is needed, and the person is asked: $($r.Asked -join ' | ')" }
  if (($r.Step -join ' | ') -notmatch '^restart: \d+ files? waits? for the next start \(.*roomlerd\.exe') { Add-Wrong "${label}: our step does not say what waits: $($r.Step -join ' | ')" }
}
Invoke-Held 'asked-4-held-1' ''
Invoke-Held 'asked-4-held-2' '/qb'
# And the next update clears that, without a question, also where it meets the moment of 2
# itself. The delete of the held one's copy comes in its run and waits for the boot, and is
# the one new entry that needs no restart: nothing ever ran from that copy.
$r = Invoke-Moment 'asked-5-next' '' -Leaves 1 -First { Invoke-Held 'asked-4-held-3' '/qn' }
if ("$($r.New)" -notlike '*\Roomler\TBM*.tmp -> (delete)') { throw "$($r.Label): the held one's copy is not the one entry that came, so this cell proves nothing: $($r.New -join '; ')" }
if ($r.Exit -ne 0 -or $r.Asked -or ($r.Step -join ' | ') -ne $gone) { Add-Wrong "$($r.Label): exit $($r.Exit), asked $($r.Asked.Count), our step says '$($r.Step -join ' | ')'; want 0, no question and '$gone'" }
$installed = Join-Path $out "asked-$n.msi"

# 4. A program still runs from the old file as a repair replaces it. Windows Installer moves
#    that file aside and leaves it to the boot: the one restart that is right although no
#    file of ours waits at its path. It stays asked for.
$r = Invoke-Asked 'asked-6-still-runs' "/fa `"$installed`" /qn" 'image'
Assert-Mode 'asked-6-still-runs' $false $version
if (-not $r.Aside) { throw 'asked-6-still-runs: no file was moved aside, so this cell proves nothing' }
if ($r.Exit -ne 3010 -or ($r.Step -join ' | ') -notmatch '^restart: \d+ files? waits? for the next start \(.*\.rbf') { Add-Wrong "asked-6-still-runs: exit $($r.Exit), our step: $($r.Step -join ' | '); want 3010 and the file that waits" }

# 5. An uninstall is as it was: its files wait for the boot because they are to go.
$r = Invoke-Asked 'asked-7-uninstall-held' "/x `"$installed`" /qb" 'now'
if ($r.Exit -ne 3010 -or $r.Asked.Count -ne 1 -or $r.Step) { Add-Wrong "asked-7-uninstall-held: exit $($r.Exit), asked: $($r.Asked -join ' | '), our step: $($r.Step -join ' | '); want 3010, the question, and no step" }
if (Get-Service Roomler -ErrorAction SilentlyContinue) { throw 'asked-7-uninstall-held: the service is still there' }

if (-not @(Get-AllPending | Where-Object { $_ -like "*$theirs -> (delete)" })) { Add-Wrong "the other product's delete no longer waits for the boot" }
if ((Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 60).LastBootUpTime -ne $boot) { Add-Wrong 'Windows was restarted' }
if ($wrong) { throw "#5216: $($wrong -join ' | ')" }
# The next step finds the lists as this one did.
foreach ($name in @($asFound.Keys)) { Restore-List $name }
Write-Host "OK: a restart is asked for where a file waits for it, and nowhere else ($missed cells made again)"
