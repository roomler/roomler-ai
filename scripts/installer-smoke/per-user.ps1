# What a Windows account has of the per-user package, and the packages the cells install.
# For dot-sourcing, after $share, $branch and $issue are set: a folder every account may
# read, the per-user MSI under test, and what a cell that is wrong is filed under. Needs
# $env:INSTALLER_RUN and $env:PM_CELLS.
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
  '0.4.189' = '838ee2c922cec4e48b23c6385273c5549081132e3d6cfa4037f6d1c8af578bf6'
  '0.4.261' = 'fa3466107632027da1b4b9c7c280b446a06a96e7292322876ae92f56b39fd19f'
  '0.4.262' = '8ca0683a657baac21f8b47c99c4bb57239bac009e82580430ecff13ef01113f3'
  '0.4.270' = '96c881866d8997e0012f1a70af30d3d9104c4f33c15fd114c3c850c20f59fc91'
  '0.4.271' = 'f0fd39b4e0c08e3589f9f21a78fb553290652260c92d447f7a9e71feaecd2d2d'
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
    Values = @(if ($key) { $key.GetValueNames() | Sort-Object })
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
# The registry values of the package with this roomlerd.exe, as a first install writes them.
$wantValues = @{}
function Test-Whole([string]$label, $state, [string]$sum, [switch]$NoTask) {
  $missing = @($package | Where-Object { $state.Names -notcontains $_ })
  if ($missing) { Add-Wrong "${label}: the package lacks $($missing -join ', ')" }
  if ($state.Sum -ne $sum) { Add-Wrong "${label}: roomlerd.exe is '$($state.Sum)', want '$sum'" }
  if (@($state.Path).Count -ne 1) { Add-Wrong "${label}: PATH has '$($state.Path -join ';')', want one entry of ours" }
  if (-not $state.Shortcut) { Add-Wrong "${label}: the Start menu has no Roomler" }
  $lost = @($wantValues[$sum] | Where-Object { $state.Values -notcontains $_ })
  if ($lost) { Add-Wrong "${label}: the registry lacks our $($lost -join ', ')" }
  if ("$($state.Says)" -notlike 'roomler *') { Add-Wrong "${label}: roomler --version says '$($state.Says)'" }
  if (-not $NoTask -and $state.Records.Tasks -ne 1) { Add-Wrong "${label}: the account has $($state.Records.Tasks) tasks of ours, want 1" }
}
# #5367 - what an update moves aside is gone when it ends.
function Test-NothingAside([string]$label, $state) {
  $aside = @($state.Names | Where-Object { $_ -match '\.[0-9a-f]{8}\.old$' })
  if ($aside) { Add-Wrong "${label}: still aside: $($aside -join ', ')" }
}
function Test-Gone([string]$label, $state) {
  if ($state.Exit -ne 0) { Add-Wrong "${label}: exited $($state.Exit), want 0" }
  if ($state.Folder) { Add-Wrong "${label}: the folder is still there, with '$($state.Names -join ', ')'" }
  if (@($state.Path).Count) { Add-Wrong "${label}: PATH still has '$($state.Path -join ';')'" }
  if ($state.Shortcut) { Add-Wrong "${label}: the shortcut is still in the Start menu" }
  if (@($state.Values).Count) { Add-Wrong "${label}: the registry still has $(@($state.Values).Count) values of ours" }
  if ($state.Records.Tasks) { Add-Wrong "${label}: the account's task is still there" }
}

# --- the cells ---
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=$issue::$what" }
# An account for this cell alone. Its profile goes with the cell: a profile here is large,
# and twenty of them filled the runner's disk.
$script:people = @()
function New-One([string]$name = "smoke-$script:cell") { $who = New-Person $name; $script:people += $who; $who }
function New-Pair { (New-One "smoke-$script:cell-a"), (New-One "smoke-$script:cell-b") }
function Remove-People {
  foreach ($who in $script:people) {
    try { Get-CimInstance Win32_UserProfile -Filter "SID='$($who.Sid)'" -OperationTimeoutSec 60 | Remove-CimInstance -OperationTimeoutSec 120 } catch { Write-Host "the profile of $($who.Name) stays: $($_.Exception.Message)" }
  }
  $script:people = @()
}
# A cell that cannot go on is wrong, and the ones after it still run.
$script:cell = 0
function Invoke-Cell([string]$title, [scriptblock]$body) {
  $script:cell++
  Write-Host "=== $script:cell. $title ($([math]::Round((Get-PSDrive C).Free / 1GB, 1)) GB free)"
  $started = [Diagnostics.Stopwatch]::StartNew()
  try { & $body } catch { Add-Wrong "cell $script:cell, ${title}: $($_.Exception.Message)" }
  Write-Host "=== $script:cell took $([int]$started.Elapsed.TotalSeconds) s"
  Remove-People
}
# The end of a script of cells.
function Complete-Cells([string]$good) {
  if ($wrong) { Write-Host "$($wrong.Count) wrong in $script:cell cells"; exit 1 }
  Write-Host "OK: $script:cell cells; $good"
}
# What a cell starts from. Without it the cell proves nothing.
function Install-First($who, [string]$label, [string]$msi, [string]$sum) {
  $state = Invoke-TheirMsi $who $label '/i' $msi ''
  if ($state.Exit -ne 0 -or $state.Sum -ne $sum) { throw "${label}: exited $($state.Exit), with roomlerd.exe '$($state.Sum)': this cell proves nothing" }
}
function Update($who, [string]$label, [string]$msi, [string]$sum) {
  $state = Invoke-TheirMsi $who $label '/i' $msi ''
  if ($state.Exit -ne 0) { Add-Wrong "${label}: the update exited $($state.Exit)" }
  Test-Whole $label $state $sum
  $state
}
function Uninstall($who, [string]$label, [string]$msi) { Test-Gone $label (Invoke-TheirMsi $who $label '/x' $msi '') }
function Get-State($who, [string]$label) { Invoke-Person $who $label '' }

# An older version that an update could not remove: its package is gone from this
# computer (docs/installation.md, "When a per-user upgrade fails"). Hands back what
# brings it back.
function Hide-Package($who, [string]$msi) {
  $version = Get-MsiValue $msi "SELECT ``Value`` FROM ``Property`` WHERE ``Property``='ProductVersion'"
  $cached = Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\$($who.Sid)\Products" |
    ForEach-Object { Get-ItemProperty "$($_.PSPath)\InstallProperties" -ErrorAction SilentlyContinue } | Where-Object DisplayVersion -eq $version | ForEach-Object LocalPackage
  if (-not $cached) { throw "no package of $version is kept for $($who.Name)" }
  foreach ($file in $cached, $msi) { Move-Item -LiteralPath $file -Destination "$file.away" }
  $cached, $msi
}
function Show-Package([string[]]$files) { foreach ($file in $files) { Move-Item -LiteralPath "$file.away" -Destination $file } }
# A copy of a published package for one cell, which may take it away.
function Copy-Package([string]$msi) {
  $path = "$share\cell-$script:cell-$(Split-Path $msi -Leaf)"
  Copy-Item -LiteralPath $msi -Destination $path
  $path
}
# The update with an older version that stays registered: what the cells behind it need.
function Update-KeepingOlder($who, [string]$label, [string]$old, [string]$msi, [string]$sum) {
  $files = Hide-Package $who $old
  $state = Update $who $label $msi $sum
  if (@($state.Records.Versions).Count -lt 2) { throw "${label}: the older version did not stay registered, so this cell proves nothing" }
  $files
}

# --- a running daemon, on this script's own account ---
# Nothing answers on this port, so the daemon retries and stays up, and it looks for no
# release.
$me = [pscustomobject]@{ Name = $env:USERNAME; Password = $null; Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value }
$folder = "$env:LOCALAPPDATA\Programs\Roomler"
$config = Join-Path $env:APPDATA 'roomler\roomler\config'
$env:ROOMLERD_AUTO_UPDATE = '0'
[Environment]::SetEnvironmentVariable('ROOMLERD_AUTO_UPDATE', '0', 'Machine')
function Get-Daemon { @(Get-CimInstance Win32_Process -Filter "Name='roomlerd.exe'" -OperationTimeoutSec 60 | Where-Object { $_.ExecutablePath -like "$folder\*" -and $_.CommandLine -match ' run( |$)' }) }
$logs = "$env:LOCALAPPDATA\roomler\roomler\data\logs"
function Start-Daemon([string]$label, [switch]$Ephemeral) {
  New-Item -ItemType Directory -Force -Path $config | Out-Null
  $none = "0" * 24
  @('server_url = "http://localhost:9"', 'agent_token = "smoke"', "agent_id = `"$none`"", "tenant_id = `"$none`"",
    'machine_id = "smoke"', 'machine_name = "smoke"', "ephemeral = $("$Ephemeral".ToLowerInvariant())") | Set-Content -Encoding ascii -Path (Join-Path $config 'config.toml')
  Start-Process -FilePath "$folder\roomlerdw.exe" -ArgumentList 'run', '--supervisor', 'task'
  Start-Sleep -Seconds 45
  $up = @(Get-Daemon)
  if ($up.Count -ne 1) { throw "${label}: want one daemon, found $($up.Count): this cell proves nothing" }
  $up[0]
}
# The daemon after a run of the installer: $old is gone within 30 s, and one new daemon is
# up within 150 s. A number alone is not $old: Windows gives it to the next process.
function Test-Daemon([string]$label, $old) {
  $clock = [Diagnostics.Stopwatch]::StartNew(); $left = $null
  do {
    $still = Get-CimInstance Win32_Process -Filter "ProcessId=$($old.ProcessId)" -OperationTimeoutSec 60 | Where-Object CreationDate -eq $old.CreationDate
    if (-not $still -and $null -eq $left) { $left = [int]$clock.Elapsed.TotalSeconds }
    $up = @(Get-Daemon | Where-Object CreationDate -ne $old.CreationDate)
    if ($up -and $null -ne $left) { break }
    Start-Sleep -Seconds 3
  } while ($clock.Elapsed.TotalSeconds -lt 150)
  $took = [int]$clock.Elapsed.TotalSeconds
  $task = Get-ScheduledTask -TaskName "Roomler-$($me.Sid)" -ErrorAction SilentlyContinue | Get-ScheduledTaskInfo -ErrorAction SilentlyContinue
  Write-Host "${label}: the old daemon left after $(if ($null -eq $left) { 'more than 150' } else { $left }) s, $($up.Count) new one(s) after $took s; the task last ran $($task.LastRunTime), result $($task.LastTaskResult), next $($task.NextRunTime)"
  if ($null -eq $left -or $left -gt 30) { Add-Wrong "${label}: the old daemon runs on" }
  if ($up.Count -ne 1) { Add-Wrong "${label}: want one new daemon, found $($up.Count)" }
}
# What an ephemeral device's daemon said of itself when it was stopped: it stays, or it
# asked the server to remove it (nothing answers here, so that fails).
function Get-LastWord($daemon) {
  $said = Get-ChildItem $logs -File -ErrorAction SilentlyContinue | Where-Object LastWriteTime -ge $daemon.CreationDate |
    Select-String -SimpleMatch 'ephemeral device NOT unenrolling', 'ephemeral device unenrolled itself', 'ephemeral self-unenroll failed'
  if ($said | Where-Object Line -match 'unenrolled itself|self-unenroll failed') { 'leaves' } elseif ($said) { 'stays' } else { 'nothing' }
}
function Remove-Daemon([string]$label, [string]$msi) {
  $null = Invoke-TheirMsi $me $label '/x' $msi ''
  Get-Process roomlerd, roomlerdw, roomler-desktop -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath $config, $logs -Recurse -Force -ErrorAction SilentlyContinue
}
