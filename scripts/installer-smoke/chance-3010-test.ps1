# #5216 - Get-ChanceFaults (chance-3010.ps1) on what two real runs logged, one a shape: each
# passes, and is red again with any one of its conditions missing. It installs nothing and
# reads nothing of the machine it runs on. The extracts leave out SourceCabKey, the package
# name of a file, and are otherwise as logged.
#   testdata/chance-3010-removed.log   from an upgrade by hand that ended 3010 by chance.
#   testdata/chance-3010-replaced.log  from held-4-let-go, from before the package said who had
#                                      our files open, so that one line is added here.
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/chance-3010.ps1"
$bad = 0; $ran = 0
function Test-Case([string]$name, [hashtable]$with, [string]$want) {
  $script:ran++
  $faults = @(Get-ChanceFaults -Label $name @with 6>&1)
  $said = @($faults | Where-Object { "$_" -like '::notice *' })
  $notice = $said.Count
  $faults = @($faults | Where-Object { $_ -is [string] })
  # A title is cut at a comma, and then the notices cannot be counted by it.
  if ($notice -and $said -notmatch '^::notice title=#5216 3010 by chance::') { $faults += "the notice has another title: $said" }
  # A red case has the one fault it was made for, so no other condition covers for it.
  $ok = if ($want) { $faults.Count -eq 1 -and $faults[0] -match $want -and $notice -eq 0 } else { $faults.Count -eq 0 -and $notice -eq 1 }
  Write-Host "$(if ($ok) { 'ok  ' } else { 'FAIL' }) ${name}: $(if ($faults) { $faults -join ' || ' } else { "accepted, with $notice notice" })"
  if (-not $ok) { $script:bad++ }
}
function Edit-Case([hashtable]$case, [hashtable]$change) { $c = $case.Clone(); foreach ($k in $change.Keys) { $c[$k] = $change[$k] }; $c }

$log = [string[]]@(Get-Content -LiteralPath "$PSScriptRoot/testdata/chance-3010-removed.log")
$case = @{ Exit = 3010; Log = $log; While = 'removed'; Pending = @(); Registered = @('0.0.5.1'); Version = '0.0.5.1'; NewFile = $true }
$file = '*1\??\C:\Program Files\Roomler\roomlerd.exe'
$copy = '*1\??\C:\Program Files\Roomler\TBM6BDF.tmp'
# Lines that neither run logged: our action's and Windows Installer's own words.
$open = 'roomler_msi_ca: stop: with the service stopped, a file of ours is open: tool.exe (4711, parent gone); the service runs again after 0.4 s. The service''s own step stops it later, as before'
$rename = 'Info 1902.Scheduling reboot operation: Renaming file C:\Program Files\Roomler\TBM6BDF.tmp to C:\Program Files\Roomler\roomlerd.exe. Must reboot to complete operation.'
$manager = 'MSI (s) (44:98) [00:30:04:750]: RESTART MANAGER: Did detect that a critical application holds file[s] in use, so a reboot will be necessary.'
Test-Case 'removed, as it was' $case ''
Test-Case 'removed, somebody had a file of ours open' (Edit-Case $case @{ Log = $log -replace 'and nobody has a file of ours open', 'and a file of ours is still open' }) 'nobody has a file of ours open'
Test-Case 'removed, no word on who had our files open' (Edit-Case $case @{ Log = $log -notmatch 'roomler_msi_ca: stop:' }) 'nobody has a file of ours open'
Test-Case 'removed, the service was never stopped' (Edit-Case $case @{ Log = $log -replace 'stop: the service is stopped.*', 'stop: no file of ours is in use' }) 'nobody has a file of ours open'
Test-Case 'removed, a second look found a file of ours open' (Edit-Case $case @{ Log = $log + $open }) 'nobody has a file of ours open'
Test-Case 'removed, a rename of our file is left to the boot' (Edit-Case $case @{ Log = $log + $rename }) 'asks for a restart for more'
Test-Case 'removed, Restart Manager asks for a restart' (Edit-Case $case @{ Log = $log + $manager }) 'asks for a restart for more'
Test-Case 'removed, for the second time in this run' (Edit-Case $case @{ Before = @('pm-3') }) 'more than one upgrade of this run'
Test-Case 'removed, the delete was not dropped' (Edit-Case $case @{ Log = $log -notmatch 'spare: dropped' }) 'did not drop the delete'
Test-Case 'removed, the delete of another file was dropped' (Edit-Case $case @{ Log = $log -replace '(spare: dropped .*\\)roomlerd\.exe', '$1roomler.exe' }) 'did not drop the delete'
Test-Case 'removed, a delete waits for the boot' (Edit-Case $case @{ Pending = @("$file -> (delete)") }) 'waiting for the boot'
Test-Case 'removed, a rename waits for the boot' (Edit-Case $case @{ Pending = @("$copy -> $file") }) 'waiting for the boot'
Test-Case 'removed, the product is not registered' (Edit-Case $case @{ Registered = @() }) 'registered: '
Test-Case 'removed, the old product is registered' (Edit-Case $case @{ Registered = @('0.0.4.1') }) 'registered: '
Test-Case 'removed, both products are registered' (Edit-Case $case @{ Registered = @('0.0.4.1', '0.0.5.1') }) 'registered: '
Test-Case 'removed, the service runs another file' (Edit-Case $case @{ NewFile = $false }) 'does not run the new'
Test-Case 'removed, another file was held too' (Edit-Case $case @{ Log = $log + 'Info 1903.Scheduling reboot operation: Deleting file C:\Program Files\Roomler\wintun.dll. Must reboot to complete operation.' }) 'not the one thing'
Test-Case 'removed, nothing says why a restart' (Edit-Case $case @{ Log = $log -notmatch 'Info 1903' }) 'not the one thing'
Test-Case 'removed, Windows restarts by itself' (Edit-Case $case @{ Exit = 1641 }) 'exited 1641'
Test-Case 'removed, the other shape asked for' (Edit-Case $case @{ While = 'replaced' }) 'held as it was replaced'

$recorded = [string[]]@(Get-Content -LiteralPath "$PSScriptRoot/testdata/chance-3010-replaced.log")
$log = @($log -match 'roomler_msi_ca: stop:') + $recorded
$case = @{ Exit = 3010; Log = $log; While = 'replaced'; Pending = @("$copy -> (delete)"); Meant = @('TBM6BDF.tmp'); Registered = @('0.4.9103'); Version = '0.4.9103'; NewFile = $true }
Test-Case 'replaced, as it was' $case ''
Test-Case 'replaced, no file of ours was in use' (Edit-Case $case @{ Log = @('roomler_msi_ca: stop: no file of ours is in use') + $recorded }) ''
Test-Case 'replaced, no word on who had our files open' (Edit-Case $case @{ Log = $recorded }) 'nobody has a file of ours open'
Test-Case 'replaced, a second look found a file of ours open' (Edit-Case $case @{ Log = $log + $open }) 'nobody has a file of ours open'
Test-Case 'replaced, a rename of our file is left to the boot' (Edit-Case $case @{ Log = $log + $rename }) 'asks for a restart for more'
Test-Case 'replaced, Restart Manager asks for a restart' (Edit-Case $case @{ Log = $log + $manager }) 'asks for a restart for more'
Test-Case 'replaced, held before and not as it was replaced' (Edit-Case $case @{ Log = $log -notmatch 'held in use\.  Close' }) 'held as it was replaced'
Test-Case 'replaced, Windows Installer replaced nothing in use' (Edit-Case $case @{ Log = $log -notmatch 'ReplacedInUseFiles' }) 'held as it was replaced'
Test-Case 'replaced, one more delete waits for the boot' (Edit-Case $case @{ Pending = @("$copy -> (delete)", "$file -> (delete)") }) 'waiting for the boot'
Test-Case 'replaced, a rename in the place of the delete' (Edit-Case $case @{ Pending = @("$copy -> $file") }) 'waiting for the boot'
Test-Case 'replaced, the old product is registered' (Edit-Case $case @{ Registered = @('0.4.9102') }) 'registered: '
Test-Case 'replaced, the service runs another file' (Edit-Case $case @{ NewFile = $false }) 'does not run the new'
Test-Case 'replaced, a failed install' (Edit-Case $case @{ Exit = 1603 }) 'exited 1603'

if ($bad) { throw "$bad of $ran cases came out wrong" }
Write-Host "OK: $ran cases"
