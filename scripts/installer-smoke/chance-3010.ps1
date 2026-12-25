# #5216 - an upgrade that ends 3010 by chance: none of our processes had a file of ours
# open, and somebody else had roomlerd.exe open for just the moment it was removed or
# replaced. The device is in order then, and only the exit code asks for a restart.
# Dot-source it; it does nothing by itself. chance-3010-test.ps1 holds the rule.

# Every pending operation of the next boot that names a file in the install folder.
function Get-Pending([string]$under = "$env:ProgramFiles\Roomler") {
  $sm = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
  foreach ($name in 'PendingFileRenameOperations', 'PendingFileRenameOperations2') {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) {
      if ("$($ops[$i])|$($ops[$i + 1])" -like "*$under\*") { "$($ops[$i]) -> $(if ($ops[$i + 1]) { $ops[$i + 1] } else { '(delete)' })" }
    }
  }
}
# The versions of the per-Machine products that are registered.
function Get-Registered {
  Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
    Where-Object { $_.DisplayName -like 'Roomler*per-Machine*' } | ForEach-Object { $_.DisplayVersion }
}

# What speaks against that chance: one string a fault, and nothing where it was it, which
# a notice then says, so that its number can be counted. -While says when the file was open:
#   removed   the old product's removal could not delete roomlerd.exe and left its delete to
#             the boot, and our later step dropped that delete;
#   replaced  Windows Installer moved the old roomlerd.exe aside and put the new one there.
# -Meant names the files whose delete at the boot is wanted, as after an exit of 0.
function Get-ChanceFaults {
  param(
    [Parameter(Mandatory)][string]$Label,
    [Parameter(Mandatory)][int]$Exit,
    [Parameter(Mandatory)][AllowEmptyCollection()][AllowEmptyString()][string[]]$Log,
    [Parameter(Mandatory)][ValidateSet('removed', 'replaced')][string]$While,
    [AllowEmptyCollection()][string[]]$Pending = @(),
    [AllowEmptyCollection()][string[]]$Meant = @(),
    [AllowEmptyCollection()][string[]]$Registered = @(),
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][bool]$NewFile
  )
  $ours = '\\Roomler\\roomlerd\.exe'
  $faults = @()
  if ($Exit -ne 3010) { $faults += "msiexec exited $Exit" }
  $nobody = 'the service is stopped.*nobody has a file of ours open'
  if ($While -eq 'replaced') { $nobody = "($nobody|no file of ours is in use)" }
  $stop = @($Log -match "roomler_msi_ca: stop: $nobody")
  if ($stop.Count -ne 1) { $faults += "the log does not say once that nobody has a file of ours open, but $($stop.Count) times" }
  if ($While -eq 'removed') {
    $why = @($Log -match 'Info 1903\.|held in use')
    if (-not $why -or @($why -notmatch "Info 1903\..*Deleting file .*$ours\. ")) { $faults += "the removal of the old roomlerd.exe is not the one thing the log gives a restart for: $($why -join ' | ')" }
    $drop = @($Log -match "roomler_msi_ca: spare: dropped the delete of .*$ours from ")
    if (-not $drop) { $faults += 'our step did not drop the delete of roomlerd.exe' }
  } else {
    $at = [array]::FindIndex([string[]]$Log, [Predicate[string]]{ $args[0] -match 'Executing op: FileCopy\(SourceName=roomlerd\.exe,' })
    $why = if ($at -ge 0) { @($Log[$at..($Log.Count - 1)] -match 'Executing op: FileCopy\(SourceName=roomlerd\.exe,|held in use') } else { @() }
    $drop = @()
    if (-not @($why -match 'roomlerd\.exe is being held in use') -or -not @($Log -match "Adding ReplacedInUseFiles property\. Its value is '1'")) { $faults += 'the log does not say that roomlerd.exe was held as it was replaced' }
  }
  $left = @($Pending | Where-Object { $p = $_; -not @($Meant | Where-Object { $p -like "*\$_ -> (delete)" }) })
  if ($left -or $Pending.Count -ne $Meant.Count) { $faults += "waiting for the boot: $($Pending -join '; '), want $(if ($Meant) { "the delete of $($Meant -join ', ')" } else { 'nothing' })" }
  if ($Registered.Count -ne 1 -or $Registered[0] -ne $Version) { $faults += "registered: $($Registered -join ', '), want $Version alone" }
  if (-not $NewFile) { $faults += 'the service does not run the new roomlerd.exe' }
  if (-not $faults) {
    Write-Host "::notice title=#5216, 3010 by chance::${Label}: msiexec exited 3010 and not 0, because somebody had the old roomlerd.exe open as it was $While. The device is in order: the service runs the new file, and nothing of ours waits for the boot$(if ($Meant) { ' but what an exit of 0 leaves too' })"
    @($stop) + $why + $drop | ForEach-Object { Write-Host "${Label}: $_" }
  }
  $faults
}
