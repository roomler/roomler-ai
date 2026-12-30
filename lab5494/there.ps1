# Runs in the session of the made-up account, at its sign-in: does what the lab asks for.
param([string]$share, [string]$name)
if ($env:USERNAME -ne $name) { exit }
"session $((Get-Process -Id $PID).SessionId), $(whoami), administrator: $(([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(544)), $(whoami /groups | Select-String 'Mandatory Label')" | Set-Content "$share\$name.ready"
$n = 1
while ($true) {
  $file = "$share\$name-$n.ps1"
  if (Test-Path "$file.go") {
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $file > "$file.out" 2>&1
    Set-Content "$file.done" $LASTEXITCODE; $n++
  } else { Start-Sleep -Milliseconds 200 }
}
