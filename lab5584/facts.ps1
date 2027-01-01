# What netsh and the store do, read on a hosted runner with made-up names. No load.
$ErrorActionPreference = 'Continue'
$key = 'HKLM:\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules'
function Ours($name) { $k = Get-Item $key; @($k.GetValueNames() | ForEach-Object { $k.GetValue($_, $null, 'DoNotExpandEnvironmentNames') } | Where-Object { $_ -like "*|Name=$name|*" }) }
function Netsh([string[]]$a) { $w = [Diagnostics.Stopwatch]::StartNew(); $o = & "$env:windir\System32\netsh.exe" advfirewall firewall @a 2>&1; $c = $LASTEXITCODE; "exit $c, $($w.ElapsedMilliseconds) ms, $((($o | Out-String) -replace '\s+', ' ').Trim())" }
function Add($name, $program) { Netsh @('add', 'rule', "name=$name", 'dir=in', 'action=allow', 'protocol=udp', "program=$program") }
function TakeOut($name, $program) { $a = @('delete', 'rule', "name=$name"); if ($program) { $a += "program=$program" }; Netsh $a }
$n = 'Lab UDP-In (x)'; $new = 'C:\Program Files\Lab\x.exe'; $old = 'D:\before\x.exe'
"system: $((Get-CimInstance Win32_OperatingSystem).Caption) $([Environment]::OSVersion.Version)"
"F6 the policy that forbids local rules"
Set-NetFirewallProfile -PolicyStore localhost -All -AllowLocalFirewallRules False
gpupdate /target:computer /force | Out-String
Get-NetFirewallProfile -PolicyStore ActiveStore | Select-Object Name, AllowLocalFirewallRules | Format-Table | Out-String
Add $n $new; "  in the store: $((Ours $n).Count)"; "  in force: $(@(Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $n -ErrorAction SilentlyContinue).Count), $((Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $n -ErrorAction SilentlyContinue | Select-Object -First 1).EnforcementStatus)"
TakeOut $n; "  left: $((Ours $n).Count)"
Set-NetFirewallProfile -PolicyStore localhost -All -AllowLocalFirewallRules NotConfigured
"F7 without the rights of an administrator"
$p = [guid]::NewGuid().ToString('N').Substring(0, 9) + 'aA1!'; net user labuser $p /add
$c = New-Object pscredential("$env:COMPUTERNAME\labuser", (ConvertTo-SecureString $p -AsPlainText -Force)); $f = 'C:\Users\Public\f7.txt'
try { Start-Process cmd.exe -Credential $c -WorkingDirectory C:\ -Wait -WindowStyle Hidden -ArgumentList "/c netsh advfirewall firewall add rule name=`"$n`" dir=in action=allow protocol=udp program=`"$new`" > $f 2>&1 & call echo exit %^errorlevel% >> $f"; (Get-Content $f -Raw) -replace '\s+', ' ' } catch { "  not read: $_" }
"  in the store: $((Ours $n).Count)"; TakeOut $n | Out-Null; net user labuser /delete | Out-Null
exit 0
