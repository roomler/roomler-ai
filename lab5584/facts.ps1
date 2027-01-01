# What netsh and the store do, read on a hosted runner with made-up names. No load.
$ErrorActionPreference = 'Continue'
$key = 'HKLM:\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules'
function Ours($name) { $k = Get-Item $key; @($k.GetValueNames() | ForEach-Object { $k.GetValue($_, $null, 'DoNotExpandEnvironmentNames') } | Where-Object { $_ -like "*|Name=$name|*" }) }
function Netsh([string[]]$a) { $w = [Diagnostics.Stopwatch]::StartNew(); $o = & "$env:windir\System32\netsh.exe" advfirewall firewall @a 2>&1; $c = $LASTEXITCODE; "exit $c, $($w.ElapsedMilliseconds) ms, $((($o | Out-String) -replace '\s+', ' ').Trim())" }
function Add($name, $program) { Netsh @('add', 'rule', "name=$name", 'dir=in', 'action=allow', 'protocol=udp', "program=$program") }
function TakeOut($name, $program) { $a = @('delete', 'rule', "name=$name"); if ($program) { $a += "program=$program" }; Netsh $a }
$n = 'Lab UDP-In (x)'; $new = 'C:\Program Files\Lab\x.exe'; $old = 'D:\before\x.exe'
"system: $((Get-CimInstance Win32_OperatingSystem).Caption) $([Environment]::OSVersion.Version)"
"F1 is the rule in the registry as soon as netsh has ended (20 times)"
$late = 0; 1..20 | ForEach-Object { $null = Add $n $new; $at = (Ours $n).Count; $null = TakeOut $n; $gone = (Ours $n).Count; if ($at -ne 1 -or $gone -ne 0) { $late++; "  round ${_}: after the add $at, after the delete $gone" } }; "  rounds where it was not: $late of 20"
"F2 two equal adds"; Add $n $new; Add $n $new; "  in the store: $((Ours $n).Count)"; Ours $n
"F3 one for another folder beside them, and the delete that names that folder"; Add $n $old; "  in the store: $((Ours $n).Count)"; TakeOut $n $old; "  left: $((Ours $n).Count)"; Ours $n
"F3b again, when nothing is there for it"; TakeOut $n $old; "  left: $((Ours $n).Count)"
"F3c another spelling of the folder"; Add $n $old; TakeOut $n $old.ToUpper(); "  left: $((Ours $n).Count)"; TakeOut $n $old | Out-Null
"F3d a rule whose path holds a variable, as the store spells it"; Add $n '%ProgramFiles%\LabOld\x.exe'; Ours $n; TakeOut $n '%ProgramFiles%\LabOld\x.exe'; "  left: $((Ours $n).Count)"
"F3e the same one, named by its full path"; Add $n '%ProgramFiles%\LabOld\x.exe'; TakeOut $n "$env:ProgramFiles\LabOld\x.exe"; "  left: $((Ours $n).Count)"
"F4 the delete by name takes all"; TakeOut $n; "  left: $((Ours $n).Count)"
"F5 the delete by name with nothing there"; TakeOut $n
"F6 the policy that forbids local rules"
Set-NetFirewallProfile -PolicyStore localhost -All -AllowLocalFirewallRules False
Get-NetFirewallProfile -PolicyStore ActiveStore | Select-Object Name, AllowLocalFirewallRules | Format-Table | Out-String
Add $n $new; "  in the store: $((Ours $n).Count)"; "  in force: $(@(Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $n -ErrorAction SilentlyContinue).Count), $((Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $n -ErrorAction SilentlyContinue | Select-Object -First 1).EnforcementStatus)"
TakeOut $n; "  left: $((Ours $n).Count)"
Set-NetFirewallProfile -PolicyStore localhost -All -AllowLocalFirewallRules NotConfigured
"F7 without the rights of an administrator"
$p = [guid]::NewGuid().ToString('N').Substring(0, 12) + 'aA1!'; net user labuser $p /add | Out-Null
$c = New-Object pscredential("$env:COMPUTERNAME\labuser", (ConvertTo-SecureString $p -AsPlainText -Force)); $f = 'C:\Users\Public\f7.txt'
try { Start-Process cmd.exe -Credential $c -WorkingDirectory C:\ -Wait -WindowStyle Hidden -ArgumentList "/c netsh advfirewall firewall add rule name=`"$n`" dir=in action=allow protocol=udp program=`"$new`" > $f 2>&1 & call echo exit %^errorlevel% >> $f"; (Get-Content $f -Raw) -replace '\s+', ' ' } catch { "  not read: $_" }
"  in the store: $((Ours $n).Count)"; TakeOut $n | Out-Null; net user labuser /delete | Out-Null
exit 0
