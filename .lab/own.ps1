# own.ps1 (#3473, throwaway): does what our published package does to its service leave a start trigger alone? The trigger is set by the lab.
@'
==== BARS, written before any reading ====
O1 after each of: a repair of 0.4.272, the update to 0.4.273, "service install --as-service" by hand, the start type is automatic and the trigger reads as it was set. Otherwise RED.
O2 after the uninstall there is no service and so no trigger. Otherwise RED.
V  the trigger reads back right after it was set, otherwise VOID.
'@
$ErrorActionPreference = 'Continue'; $d = 'C:\lab3473'; New-Item -ItemType Directory -Force $d | Out-Null
& "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /unsafe /platform:x64 /r:System.ServiceProcess.dll "/out:$d\lab.exe" .lab\lab.cs
[Environment]::SetEnvironmentVariable('ROOMLERD_UPDATE_URL', 'http://localhost:9099/none', 'Machine')
function Msi($what, $v) { $p = Start-Process msiexec.exe -ArgumentList $what, "`"$((Get-ChildItem "pk\roomlerd-$v-*.msi").FullName)`"", '/qn', '/norestart' -Wait -PassThru; "msiexec $what $v : $($p.ExitCode)" }
function Look($when) { $s = (sc.exe qc Roomler | Select-String 'START_TYPE' | ForEach-Object { $_.Line.Trim() }); $t = (sc.exe qtriggerinfo Roomler | Out-String).Trim(); "--- $when : $s, $((Get-Service Roomler -EA SilentlyContinue).Status)"; if ($script:set -and $t -ne $script:set) { "RED, the trigger reads now:`n$t" } elseif ($script:set -and $s -match 'AUTO_START') { 'O1 GREEN' } elseif ($script:set) { 'O1 RED' } else { $t }; $script:now = $t }
$guid = (Get-WinEvent -ListProvider 'Service Control Manager').Id; "provider: $guid"; Msi '/i' '0.4.272'; Look 'installed, no trigger yet'; $shown = (Get-Service Roomler).DisplayName; "display name: $shown"
$h = { param($s) -join ([Text.Encoding]::Unicode.GetBytes($s) | ForEach-Object { $_.ToString('x2') }) }; & "$d\lab.exe" trigger Roomler $guid 3:02 "2:$(& $h "$shown`0")"; Look 'the trigger set'; $script:set = $script:now; if ($set -notmatch $guid) { 'V VOID: it does not read back' }
Msi '/fa' '0.4.272'; Look 'repaired'; Msi '/i' '0.4.273'; Look 'updated'; & "$env:ProgramFiles\Roomler\roomlerd.exe" service install --as-service 2>&1 | Select-Object -Last 3; Look 'service install by hand'
Msi '/x' '0.4.273'; Start-Sleep 5; $left = Get-Service Roomler -EA SilentlyContinue; "O2 $(if ($left) { 'RED' } else { 'GREEN' })"
exit 0
