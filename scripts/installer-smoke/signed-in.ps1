# Accounts that are signed in to a session of their own, for cells that `Invoke-As` of
# account.ps1 cannot make: that one starts a program in this script's own session, where
# the account's task never runs, and Windows says of nobody that he is signed in.
# A session here is one of Remote Desktop, from this computer to itself. Runs on a throwaway
# Windows runner, as an administrator. For dot-sourcing, after account.ps1 and $share, a
# folder every account may write; it takes the place of account.ps1's Invoke-As.
function Enable-SignIn {
  Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' -Name fDenyTSConnections -Value 0 -Type DWord
  # No question about the certificate, and the password comes from cmdkey.
  $client = 'HKCU:\Software\Microsoft\Terminal Server Client'
  if (-not (Test-Path $client)) { New-Item -Path $client -Force | Out-Null }
  Set-ItemProperty $client -Name AuthenticationLevelOverride -Value 0 -Type DWord
  $creds = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CredentialsDelegation'
  foreach ($rule in 'AllowSavedCredentials', 'AllowSavedCredentialsWhenNTLMOnly') {
    New-Item -Path "$creds\$rule" -Force | Out-Null
    Set-ItemProperty $creds -Name $rule -Value 1 -Type DWord
    Set-ItemProperty $creds -Name "ConcatenateDefaults_$rule" -Value 1 -Type DWord
    Set-ItemProperty "$creds\$rule" -Name 1 -Value 'TERMSRV/*'
  }
  Start-Service TermService
}
# What runs in the session, from its sign-in on: each command in a process of its own, so
# that one that waits does not stop the next.
@'
param([string]$share)
$me = $env:USERNAME
if (-not (Test-Path "$share\$me.wanted")) { exit }
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(544)
"session $((Get-Process -Id $PID).SessionId), administrator $admin" | Set-Content "$share\$me.ready"
$n = 1
while ($true) {
  $file = "$share\$me-$n.ps1"
  if (Test-Path "$file.go") {
    Start-Process powershell.exe -WindowStyle Hidden -ArgumentList "-NoProfile -ExecutionPolicy Bypass -Command `"& '$file' > '$file.out' 2>&1; Set-Content '$file.done' done`""
    $n++
  } else { Start-Sleep -Milliseconds 200 }
}
'@ | Set-Content -LiteralPath "$share\in-session.ps1" -Encoding ascii

# An account that is no administrator, signed in. A server lets two active sessions in, and
# the runner's own at the console is one of them: before a second person signs in, the first
# one's session has to be disconnected.
function New-SignedIn([string]$name) {
  $who = New-Person $name
  Add-LocalGroupMember -SID 'S-1-5-32-555' -Member $name
  Set-Content -LiteralPath "$share\$name.wanted" -Value 'wanted'
  Set-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -Name smoke-in-session -Value "powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File $share\in-session.ps1 $share"
  # One address for each, or the second would get the first one's password.
  $script:signedIn = 1 + [int]$script:signedIn
  $at = "127.0.0.$(1 + $script:signedIn)"
  & cmdkey.exe "/generic:TERMSRV/$at" "/user:$env:COMPUTERNAME\$name" "/pass:$($who.Password)" | Out-Null
  $clock = [Diagnostics.Stopwatch]::StartNew()
  foreach ($try in 1..2) {
    $rdp = Start-Process mstsc.exe -ArgumentList "/v:$at", '/w:1024', '/h:768' -PassThru
    $until = $clock.Elapsed.TotalSeconds + 90
    while (-not (Test-Path "$share\$name.ready") -and $clock.Elapsed.TotalSeconds -lt $until) { Start-Sleep -Milliseconds 500 }
    if (Test-Path "$share\$name.ready") { break }
    if (-not $rdp.HasExited) { $rdp.Kill() }
  }
  & cmdkey.exe "/delete:TERMSRV/$at" | Out-Null
  $global:LASTEXITCODE = 0
  if (-not (Test-Path "$share\$name.ready")) { throw "$name got no session in two tries: nothing here proves anything" }
  $said = "$(Get-Content "$share\$name.ready")"
  Write-Host "${name}: $said, after $([int]$clock.Elapsed.TotalSeconds) s"
  if ($said -notmatch '^session ([1-9]\d*), administrator False$') { throw "${name}: want a session of its own and no administrator, it says: $said" }
  $who | Add-Member Session ([int]$Matches[1])
  $who | Add-Member Rdp $rdp
  $who | Add-Member Asked 0
  $who | Add-Member Home (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$($who.Sid)").ProfileImagePath
  $who
}
# As after "Switch user": signed in, with every program running, and not at the screen.
function Disconnect-Session($who) {
  & tsdiscon.exe $who.Session 2>&1 | Out-Host
  $global:LASTEXITCODE = 0
  Start-Sleep -Seconds 2
  if (-not $who.Rdp.HasExited) { $who.Rdp.Kill() }
}
function Close-Session($who) {
  $theirs = @(Get-CimInstance Win32_Process -Filter "Name='explorer.exe' OR Name='powershell.exe'" -OperationTimeoutSec 60 |
      Where-Object { (Invoke-CimMethod -InputObject $_ -MethodName GetOwnerSid -OperationTimeoutSec 60).Sid -eq $who.Sid })
  $session = $theirs | Where-Object SessionId | Select-Object -First 1 -ExpandProperty SessionId
  if ($session) { & logoff.exe $session 2>&1 | Out-Null; $global:LASTEXITCODE = 0 }
  Start-Sleep -Seconds 2
  if (-not $who.Rdp.HasExited) { $who.Rdp.Kill() }
}
# $command in the session of $who. Hands back its file, for Wait-There.
function Start-There($who, [string]$command) {
  $who.Asked++
  $file = "$share\$($who.Name)-$($who.Asked).ps1"
  Set-Content -LiteralPath $file -Value $command -Encoding ascii
  Set-Content -LiteralPath "$file.go" -Value 'go'
  $file
}
function Wait-There([string]$file, [int]$seconds) {
  $clock = [Diagnostics.Stopwatch]::StartNew()
  while (-not (Test-Path -LiteralPath "$file.done")) {
    if ($clock.Elapsed.TotalSeconds -gt $seconds) { return $null }
    Start-Sleep -Milliseconds 200
  }
  (Get-Content -LiteralPath "$file.out" -Raw) + ''
}
# As account.ps1's: $command as that person, and what it said. One that is not over in time
# has a window that nobody answers, or stands still: a picture of that session, and its end.
function Invoke-As($who, [string]$label, [string]$command, [int]$seconds = 300) {
  $text = Wait-There (Start-There $who $command) $seconds
  if ($null -eq $text) {
    Save-InstallerEvidence $label
    $picture = "$share\$label.png"
    $null = Wait-There (Start-There $who @"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
`$b = [System.Windows.Forms.SystemInformation]::VirtualScreen
`$bmp = New-Object System.Drawing.Bitmap `$b.Width, `$b.Height
[System.Drawing.Graphics]::FromImage(`$bmp).CopyFromScreen(`$b.Location, [System.Drawing.Point]::Empty, `$b.Size)
`$bmp.Save('$picture')
"@) 20
    Copy-Item -LiteralPath $picture -Destination (Join-Path $env:RUNNER_TEMP 'msi-logs') -ErrorAction SilentlyContinue
    Get-Process msiexec -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    throw "${label}: not over after $seconds s"
  }
  $text -split "`r?`n" | Where-Object { $_ } | ForEach-Object { Write-Host "  $label | $_" }
  [pscustomobject]@{ Exit = 0; Text = $text }
}
