# #5216 - an upgrade that ends 3010 by chance: as the service had stopped, nobody had a
# file of ours open, and then roomlerd.exe was open for just the moment it was removed or
# replaced. The device is in order then, and only the exit code asks for a restart.
# Who had it open is not known: somebody else, or a step of ours that had just ended. The
# old product's removal runs roomlerd.exe itself (`service uninstall`) right before it
# deletes it: about 5 ms after that step's last line in the run that showed this. A step
# of ours that outlives its action would do it again, so one such end a run passes (-Before).
# Dot-source it; it does nothing by itself. chance-3010-test.ps1 holds the rule.
# Since DropNeedlessRestart (restart-question.ps1) such a run ends 0, and is only told of.
# What is left for the rule is one where a file that was moved aside waits as well.

# Who has roomlerd.exe open in that moment: Windows' own trace of processes and file calls
# beside one run, kept for its reader only where the case came about. A second or two a run.
function Start-FileTrace {
  $script:traceFile = Join-Path $env:RUNNER_TEMP 'smoke-5216.etl'
  Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
  & logman.exe start 'NT Kernel Logger' -p 'Windows Kernel Trace' 0x06000203 -o $traceFile -f bin -max 400 -bs 1024 -nb 64 256 -ets | Out-Null
  # Somebody else's trace runs already: then this run goes without, and fails nothing.
  $script:traced = $LASTEXITCODE -eq 0
  if (-not $script:traced) { Write-Host "no trace beside this run: logman exited $LASTEXITCODE" }
  $global:LASTEXITCODE = 0
}
# Every program that opened roomlerd.exe while it ran, with its number, from tracerpt's CSV:
# a file call names its thread at least, and a process or a thread names its own number.
function Get-WhoOpened([string]$etl, [int]$show = 0) {
  $csv = "$etl.csv"
  & tracerpt.exe $etl -o $csv -of CSV -y | Out-Null
  $global:LASTEXITCODE = 0
  $names = @{}; $owner = @{}; $who = [ordered]@{}; $calls = @(); $shown = @{}
  foreach ($line in [IO.File]::ReadLines($csv)) {
    $c = $line.Split(','); $kind = $c[0].Trim()
    if ($show -and ($kind -ne 'FileIo' -or $line -match 'roomlerd\.exe') -and ($shown["$kind$($c[1])"] += 1) -le $show) { Write-Host "trace: $($line -replace '\s+', ' ')" }
    if ($c.Count -lt 22) { continue }
    if ($kind -eq 'Process' -and $line -match '"([^"\\]+\.\w+)"') { $names[$c[20].Trim()] = $Matches[1] }
    elseif ($kind -eq 'Thread') { $owner[$c[20].Trim()] = $c[19].Trim() }
    elseif ($kind -eq 'FileIo' -and $c[1].Trim() -eq 'Create' -and $line -match '\\Roomler\\roomlerd\.exe"') { $calls += , @($c[9].Trim(), $c[10].Trim()) }
  }
  foreach ($call in $calls) {
    $id = if ($names.ContainsKey($call[0])) { $call[0] } else { "$($owner[$call[1]])" }
    if (-not $id) { $id = $call[0] }
    $who["$($names[$id]) ($([Convert]::ToInt64($id, 16)))"] = $true
  }
  Remove-Item -LiteralPath $csv -Force
  @($who.Keys)
}
function Stop-FileTrace([string]$label, [string]$log) {
  if ($script:traced) { & logman.exe stop 'NT Kernel Logger' -ets | Out-Null; $global:LASTEXITCODE = 0 }
  if (@(Select-String -LiteralPath $log -Pattern 'Info 1903\..*Deleting file .*\\Roomler\\roomlerd\.exe\.' -ErrorAction SilentlyContinue)) {
    Write-Host "::notice title=#5216 open for a moment::${label}: roomlerd.exe was open as the old product's removal deleted it$(if ($script:traced) { '; the artifact who-had-roomlerd-open says who' })"
    if ($script:traced) {
      $to = Join-Path $env:RUNNER_TEMP 'who-had-roomlerd-open'
      New-Item -ItemType Directory -Path $to -Force | Out-Null
      Move-Item -LiteralPath $traceFile -Destination (Join-Path $to "$label.etl") -Force
      Copy-Item -LiteralPath $log -Destination $to -Force
      Get-Process | Sort-Object Id | ForEach-Object { "$($_.Id) $($_.ProcessName)" } | Set-Content -LiteralPath (Join-Path $to "$label.processes.txt")
      'WHO_HAD_ROOMLERD_OPEN=1' | Out-File -FilePath $env:GITHUB_ENV -Append
    }
  }
  Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
}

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
# -Before names the upgrades of this run that ended so already.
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
    [Parameter(Mandatory)][bool]$NewFile,
    [AllowEmptyCollection()][string[]]$Before = @()
  )
  $ours = '\\Roomler\\roomlerd\.exe'
  $faults = @()
  if ($Exit -ne 3010) { $faults += "msiexec exited $Exit" }
  $nobody = 'the service is stopped.*nobody has a file of ours open'
  if ($While -eq 'replaced') { $nobody = "($nobody|no file of ours is in use)" }
  $stop = @($Log -match 'roomler_msi_ca: stop:')
  if ($stop.Count -ne 1 -or $stop[0] -notmatch "stop: $nobody") { $faults += "the log does not say once, and nothing else, that nobody has a file of ours open: $($stop -join ' | ')" }
  $more = @($Log -match 'Info 1902\..*\\Roomler\\|RESTART MANAGER: .*a reboot will be necessary')
  if ($more) { $faults += "the log asks for a restart for more than roomlerd.exe held for a moment: $($more -join ' | ')" }
  if ($Before) { $faults += "more than one upgrade of this run ended so, $($Before -join ', ') before this one: that is no chance, look for a step of ours that has not ended as the old roomlerd.exe goes" }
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
    Write-Host "::notice title=#5216 3010 by chance::${Label}: msiexec exited 3010 and not 0, because the old roomlerd.exe was open as it was $While, by somebody or by a step of ours that had just ended. The device is in order: the service runs the new file, and nothing of ours waits for the boot$(if ($Meant) { ' but what an exit of 0 leaves too' })"
    @($stop) + $why + $drop | ForEach-Object { Write-Host "${Label}: $_" }
  }
  $faults
}
