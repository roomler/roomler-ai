# Another account for the cells of this folder: made here, no administrator, and gone
# with the throwaway runner. For dot-sourcing, after $share is set: a folder every
# account may read, where the commands of Invoke-As go.
function New-Person([string]$name) {
  $password = 'aA1!' + [guid]::NewGuid().ToString('N')
  $user = New-LocalUser -Name $name -Password (ConvertTo-SecureString $password -AsPlainText -Force) -PasswordNeverExpires
  Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $name
  [pscustomobject]@{ Name = $name; Password = $password; Sid = $user.SID.Value }
}
# $command in Windows PowerShell 5.1, as that person and with that person's own
# environment and hive: what Process passes on when nothing here names one.
function Invoke-As($who, [string]$label, [string]$command) {
  $file = "$share\$label.ps1"
  Set-Content -LiteralPath $file -Value $command -Encoding ascii
  $start = [Diagnostics.ProcessStartInfo]::new("$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe", "-NoProfile -ExecutionPolicy Bypass -File `"$file`"")
  $start.UserName = $who.Name; $start.Domain = $env:COMPUTERNAME; $start.PasswordInClearText = $who.Password; $start.LoadUserProfile = $true
  $start.UseShellExecute = $false; $start.WorkingDirectory = $share; $start.RedirectStandardOutput = $true; $start.RedirectStandardError = $true
  $p = [Diagnostics.Process]::Start($start)
  $out = $p.StandardOutput.ReadToEndAsync(); $err = $p.StandardError.ReadToEndAsync()
  if (-not $p.WaitForExit(300000)) {
    Save-InstallerEvidence $label
    $p.Kill($true)
    throw "${label}: still running after 300 s"
  }
  $text = $out.Result + "`n" + $err.Result
  "exit $($p.ExitCode)`n$text" -split "`r?`n" | Where-Object { $_ } | ForEach-Object { Write-Host "  $label | $_" }
  [pscustomobject]@{ Exit = $p.ExitCode; Text = $text }
}

# On a server edition Windows Installer refuses a standard user's install unless a
# policy says otherwise (1625); a client edition, which people have, does not.
# Hands back what was there, for Restore-UserInstalls.
$installerPolicy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Installer'
function Enable-UserInstalls {
  if (-not (Test-Path $installerPolicy)) { New-Item -Path $installerPolicy -Force | Out-Null }
  $was = (Get-Item $installerPolicy).GetValue('DisableMSI')
  Set-ItemProperty -Path $installerPolicy -Name DisableMSI -Value 0 -Type DWord
  $was
}
function Restore-UserInstalls($was) {
  if ($null -eq $was) { Remove-ItemProperty -Path $installerPolicy -Name DisableMSI } else { Set-ItemProperty -Path $installerPolicy -Name DisableMSI -Value $was -Type DWord }
}
