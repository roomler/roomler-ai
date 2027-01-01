# #5367 — in none of this job's runs did Windows Installer lose the helper process that our
# steps run in.
#
# When that process crashes, Windows Installer starts another one and goes on. Nothing else
# tells: the exit code is that of a good run, and the Application log has no event 1000 for
# it (measured: the helper ended with 0xC0000005, and none came, as for any program that has
# Windows' error box turned off). The run's own verbose log has one line.
#
# So this reads every log of a run on this computer. A job in which none of them has a step
# of a DLL proves nothing, and fails.
param([string[]]$In = @($env:RUNNER_TEMP, "$env:ProgramData\roomler*", "$env:SystemRoot\Temp", $env:PUBLIC, 'C:\Users\*\AppData\Local', 'C:\smoke*'), [datetime]$Since = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime)
$ErrorActionPreference = 'Stop'
$step = 'Invoking remote custom action'
$lost = 'Lost connection to custom action server process'
$there = @($In | Where-Object { $_ } | ForEach-Object { Get-Item -Path $_ -Force -ErrorAction SilentlyContinue } | ForEach-Object FullName)
$logs = @(if ($there) { Get-ChildItem -LiteralPath $there -Recurse -File -Force -Filter '*.log' -ErrorAction SilentlyContinue | Where-Object LastWriteTime -ge $Since | Sort-Object FullName -Unique })
$with = 0; $wrong = 0
foreach ($log in $logs) {
  $lines = @(Select-String -LiteralPath $log.FullName -SimpleMatch $step, $lost -ErrorAction SilentlyContinue)
  if ($lines | Where-Object { $_.Line.Contains($step) }) { $with++ }
  foreach ($line in $lines | Where-Object { $_.Line.Contains($lost) }) {
    $wrong++
    $before = @($lines | Where-Object { $_.LineNumber -lt $line.LineNumber } | Select-Object -Last 1)
    Write-Host "::error::$($log.Name):$($line.LineNumber): $($line.Line.Trim())$(if ($before) { " Before it: $($before[0].Line.Trim())" })"
  }
}
Write-Host "$($logs.Count) logs, $with of them of a run with steps of a DLL"
if ($wrong) { Write-Host "$wrong times a helper process was lost"; exit 1 }
if (-not $with) { throw 'no log here is of a run with a step of ours: this look proves nothing' }
Write-Host 'OK: Windows Installer lost no helper process'
