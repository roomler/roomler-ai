# What a Windows account has of the per-user package, and the packages the cells install.
# For dot-sourcing, after $share and $branch are set: a folder every account may read,
# and the per-user MSI under test. Needs $env:PM_CELLS (Edit-Msi, Get-MsiValue).
. "$PSScriptRoot\account.ps1"
$theirLogs = "$share\logs"
New-Item -ItemType Directory -Path $theirLogs -Force | Out-Null
icacls $theirLogs /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
$package = 'LICENSE.txt', 'README.txt', 'msvcp140.dll', 'roomler.exe', 'roomlerd.exe', 'roomlerdw.exe', 'vcruntime140.dll', 'vcruntime140_1.dll', 'wintun.dll'

# Restart Manager ends whoever has one of our files open, the runner's own daemon too
# (#5355, docs/testing.md "A lost Windows job"): off by the policy.
function Disable-RestartManager {
  if (-not (Test-Path $installerPolicy)) { New-Item -Path $installerPolicy -Force | Out-Null }
  New-ItemProperty -Path $installerPolicy -Name 'DisableAutomaticApplicationShutdown' -PropertyType DWord -Value 1 -Force | Out-Null
}

# A published per-user package, by its version and its sha256.
$published = @{
  '0.4.261' = 'fa3466107632027da1b4b9c7c280b446a06a96e7292322876ae92f56b39fd19f'
  '0.4.262' = '8ca0683a657baac21f8b47c99c4bb57239bac009e82580430ecff13ef01113f3'
}
function Save-Published([string]$version) {
  $path = Join-Path $share "$version.msi"
  $url = "https://github.com/$env:GITHUB_REPOSITORY/releases/download/agent-v$version/roomlerd-$version-x86_64-pc-windows-msvc.msi"
  Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -MaximumRetryCount 3 -RetryIntervalSec 5 -Uri $url -OutFile $path
  $got = (Get-FileHash -LiteralPath $path).Hash.ToLowerInvariant()
  if ($got -ne $published[$version]) { throw "agent-v${version}: sha256 $got, want $($published[$version])" }
  $path
}

# $branch as the release $version, with $more changed in it.
function New-Build([string]$version, [string]$name, [string[]]$more) {
  $path = Join-Path $share $name
  Copy-Item -LiteralPath $branch -Destination $path -Force
  $code = '1F2D7B1C-8B2F-4D2E-B1A3-6B1E2C7E4D91'
  $programs = foreach ($row in "``FileName``='roomlerd.exe'", "``File``='roomlerdw_exe'", "``FileName``='roomler.exe'") {
    if (-not (Get-MsiValue $path "SELECT ``FileName`` FROM ``File`` WHERE $row")) { throw "no $row in the File table" }
    "UPDATE ``File`` SET ``Version``='$version.0' WHERE $row"
  }
  Edit-Msi $path (@(
      "UPDATE ``Property`` SET ``Value``='$version' WHERE ``Property``='ProductVersion'",
      "UPDATE ``Property`` SET ``Value``='{$([guid]::NewGuid().ToString().ToUpperInvariant())}' WHERE ``Property``='ProductCode'",
      "DELETE FROM ``Upgrade``",
      "INSERT INTO ``Upgrade`` (``UpgradeCode``, ``VersionMax``, ``Attributes``, ``ActionProperty``) VALUES ('{$code}', '$version', 5, 'WIX_UPGRADE_DETECTED')",
      "INSERT INTO ``Upgrade`` (``UpgradeCode``, ``VersionMin``, ``Attributes``, ``ActionProperty``) VALUES ('{$code}', '$version', 2, 'WIX_DOWNGRADE_DETECTED')"
    ) + $programs + $more)
  $wi = New-Object -ComObject WindowsInstaller.Installer
  $info = $wi.GetType().InvokeMember('SummaryInformation', 'GetProperty', $null, $wi, @([string]$path, 1))
  [void]$info.GetType().InvokeMember('Property', 'SetProperty', $null, $info, @(9, "{$([guid]::NewGuid().ToString().ToUpperInvariant())}"))
  [void]$info.GetType().InvokeMember('Persist', 'InvokeMethod', $null, $info, $null)
  Remove-Variable info, wi
  [GC]::Collect(); [GC]::WaitForPendingFinalizers()
  $path
}
# The task's registration, the last step ahead of the commit, asks for a verb there is
# not, and its failure counts (64 is "continue").
function New-FailingBuild([string]$version, [string]$name) {
  $type = [int](Get-MsiValue $branch "SELECT ``Type`` FROM ``CustomAction`` WHERE ``Action``='RegisterAutostart'")
  New-Build $version $name @("UPDATE ``CustomAction`` SET ``Type``=$($type -band -bnot 64), ``Target``='no-such-verb' WHERE ``Action``='RegisterAutostart'")
}

# This script's own account, for the cells that need a daemon.
function Get-Me { [pscustomobject]@{ Name = $env:USERNAME; Password = $null; Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value } }
$see = @'
$d = "$env:LOCALAPPDATA\Programs\Roomler"
$exe = "$d\roomlerd.exe"
$names = @(Get-ChildItem -LiteralPath $d -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name } | Sort-Object)
$key = Get-Item 'HKCU:\Software\Roomler\Agent' -ErrorAction SilentlyContinue
$says = $null
if (Test-Path -LiteralPath "$d\roomler.exe") { $says = "$(& "$d\roomler.exe" --version 2>&1 | Select-Object -First 1)" }
$sum = $null
if (Test-Path -LiteralPath $exe) { $sum = (Get-FileHash -LiteralPath $exe).Hash.Substring(0, 12) }
'STATE ' + (@{
    Names = $names; Folder = (Test-Path -LiteralPath $d); Sum = $sum; Says = $says
    Path = @([Environment]::GetEnvironmentVariable('PATH', 'User') -split ';' | Where-Object { $_ -like '*Roomler*' })
    Shortcut = (Test-Path -LiteralPath "$([Environment]::GetFolderPath('Programs'))\Roomler\Roomler.lnk")
    Values = $(if ($key) { @($key.GetValueNames() | Sort-Object) } else { @() })
  } | ConvertTo-Json -Compress)
'@
# Windows Installer's own records of the account: the versions registered, and how many
# products count as users of the component 3A8C9F21-... (its GUID, packed), which every
# per-user package has had since the first.
function Get-Records($who) {
  $base = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\$($who.Sid)"
  $versions = @(Get-ChildItem "$base\Products" -ErrorAction SilentlyContinue | ForEach-Object { (Get-ItemProperty "$($_.PSPath)\InstallProperties" -ErrorAction SilentlyContinue).DisplayVersion } | Sort-Object)
  $component = Get-Item "$base\Components\12F9C8A3D7E4E8A4F9B3D8C1E2F7A526" -ErrorAction SilentlyContinue
  $tasks = @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object TaskName -eq "Roomler-$($who.Sid)")
  [pscustomobject]@{ Versions = $versions; Users = $(if ($component) { $component.ValueCount } else { 0 }); Tasks = $tasks.Count }
}
# As $who: $command, and then what the account has.
function Invoke-Person($who, [string]$label, [string]$command) {
  $text = if ($who.Password) { (Invoke-As $who $label "$command`n$see`nexit 0").Text } else {
    Set-Content -LiteralPath "$share\$label.ps1" -Value "$command`n$see" -Encoding ascii
    (powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$share\$label.ps1" | ForEach-Object { Write-Host "  $label | $_"; $_ }) -join "`n"
  }
  if ($text -notmatch '(?m)^STATE (\{.*\})\r?$') { throw "${label}: the account's state could not be read" }
  $state = $Matches[1] | ConvertFrom-Json
  $state | Add-Member Records (Get-Records $who)
  $state | Add-Member Exit $(if ($text -match '(?m)^EXIT (-?\d+)\r?$') { [int]$Matches[1] } else { $null })
  $r = $state.Records
  Write-Host "${label}: exit $($state.Exit); files $(@($package | Where-Object { $state.Names -contains $_ }).Count) of $($package.Count) ($($state.Sum)), PATH $(@($state.Path).Count), shortcut $($state.Shortcut), tasks $($r.Tasks); registered $($r.Versions -join ', '), users of the component $($r.Users)"
  $state
}
# One run of msiexec as $who: `/i`, `/x` or `/f` of $msi.
function Invoke-TheirMsi($who, [string]$label, [string]$verb, [string]$msi, [string]$props) {
  $log = "$theirLogs\$label.log"
  $state = Invoke-Person $who $label "`$p = Start-Process msiexec.exe -ArgumentList '$verb `"$msi`" /qn /norestart /l*v `"$log`" $props' -PassThru; `$null = `$p.Handle; `$p.WaitForExit(); `"EXIT `$(`$p.ExitCode)`""
  Get-Content -LiteralPath $log -ErrorAction SilentlyContinue | Where-Object { $_ -match 'Component: (AgentExe|AgentExeFile); ' } |
    ForEach-Object { Write-Host "  $label | $($_ -replace '^.*?\]: ', '')" }
  $state
}

# --- what a cell wants ---
function Test-Whole([string]$label, $state, [string]$sum, [switch]$NoTask) {
  $missing = @($package | Where-Object { $state.Names -notcontains $_ })
  if ($missing) { Add-Wrong "${label}: the package lacks $($missing -join ', ')" }
  if ($state.Sum -ne $sum) { Add-Wrong "${label}: roomlerd.exe is '$($state.Sum)', want '$sum'" }
  if (@($state.Path).Count -ne 1) { Add-Wrong "${label}: PATH has '$($state.Path -join ';')', want one entry of ours" }
  if (-not $state.Shortcut) { Add-Wrong "${label}: the Start menu has no Roomler" }
  if ("$($state.Says)" -notlike 'roomler *') { Add-Wrong "${label}: roomler --version says '$($state.Says)'" }
  if (-not $NoTask -and $state.Records.Tasks -ne 1) { Add-Wrong "${label}: the account has $($state.Records.Tasks) tasks of ours, want 1" }
}
function Test-Gone([string]$label, $state) {
  if ($state.Exit -ne 0) { Add-Wrong "${label}: exited $($state.Exit), want 0" }
  if ($state.Folder) { Add-Wrong "${label}: the folder is still there, with '$($state.Names -join ', ')'" }
  if (@($state.Path).Count) { Add-Wrong "${label}: PATH still has '$($state.Path -join ';')'" }
  if ($state.Shortcut) { Add-Wrong "${label}: the shortcut is still in the Start menu" }
  if (@($state.Values).Count) { Add-Wrong "${label}: the registry still has $(@($state.Values).Count) values of ours" }
  if ($state.Records.Tasks) { Add-Wrong "${label}: the account's task is still there" }
}
