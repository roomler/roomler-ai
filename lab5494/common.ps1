# Throwaway (#5494). What both halves share: the published packages, the helper program,
# one msiexec run, and what is there after it. On a throwaway GitHub runner only.
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$work = Join-Path $env:RUNNER_TEMP 'lab5494'
$raw = Join-Path $work 'raw'
New-Item -ItemType Directory -Path $work, $raw -Force | Out-Null
$tools = Join-Path $work 'lab-holder.exe'
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /optimize+ /target:winexe "/out:$tools" "$here\LabTools.cs" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "csc exited $LASTEXITCODE" }
# No update channel, from the first start on.
$env:ROOMLERD_AUTO_UPDATE = '0'
[Environment]::SetEnvironmentVariable('ROOMLERD_AUTO_UPDATE', '0', 'Machine')

Add-Type -Namespace Lab -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern uint K32GetMappedFileNameW(IntPtr process, IntPtr address, System.Text.StringBuilder name, uint size);
public static string MappedFile(int pid) {
  System.Diagnostics.Process.EnterDebugMode();
  using (var p = System.Diagnostics.Process.GetProcessById(pid)) {
    var name = new System.Text.StringBuilder(1024);
    if (K32GetMappedFileNameW(p.Handle, p.MainModule.BaseAddress, name, 1024) == 0) throw new InvalidOperationException("GetMappedFileName: " + Marshal.GetLastWin32Error());
    return name.ToString();
  }
}
'@

function Show-Machine {
  $os = Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 60
  Write-Host "MACHINE $($os.Caption) $($os.Version), image $env:ImageOS $env:ImageVersion, $($env:NUMBER_OF_PROCESSORS) processors, last start $($os.LastBootUpTime.ToUniversalTime().ToString('o'))"
  try { $m = Get-MpComputerStatus; Write-Host "MACHINE Defender: service=$($m.AMServiceEnabled) realtime=$($m.RealTimeProtectionEnabled) onaccess=$($m.OnAccessProtectionEnabled) behaviour=$($m.BehaviorMonitorEnabled) mode=$($m.AMRunningMode) engine=$($m.AMEngineVersion)" } catch { Write-Host "MACHINE Defender: no answer ($($_.Exception.Message))" }
  try { $p = Get-MpPreference; Write-Host "MACHINE Defender: exclusions=$($p.ExclusionPath -join ',') realtime-off=$($p.DisableRealtimeMonitoring)" } catch { }
  Write-Host "MACHINE services: $((Get-Service WinDefend, WSearch, PcaSvc, DiagTrack, SysMain, WdNisSvc, MDCoreSvc, Sense, Winmgmt, AeLookupSvc -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Name)=$($_.Status)" }) -join ' ')"
  Write-Host "MACHINE filters: $((& fltmc.exe filters 2>&1 | Select-Object -Skip 3 | ForEach-Object { ($_ -split '\s+')[0] }) -join ' ')"
  $global:LASTEXITCODE = 0
}

# A published package, by its release: its sha256 file and its signature are checked.
function Get-Package([string]$version, [string]$flavour) {
  $name = "roomlerd-0.4.$version$(if ($flavour -eq 'machine') { '-perMachine' })-x86_64-pc-windows-msvc.msi"
  $dir = Join-Path $work "pkg-$version-$flavour"
  $path = Join-Path $dir $name
  if (Test-Path -LiteralPath $path) { return $path }
  New-Item -ItemType Directory -Path $dir -Force | Out-Null
  if ($env:BUILD_VERSION -eq $version) {
    & gh run download $env:BUILD_RUN --repo $env:GITHUB_REPOSITORY --name windows-msi --dir $dir 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $path)) { throw "no $name in the build $env:BUILD_RUN" }
  } else { foreach ($try in 1..4) {
    & gh release download "agent-v0.4.$version" --repo $env:GITHUB_REPOSITORY --pattern $name --pattern "$name.sha256" --dir $dir --clobber 2>&1 | Out-Host
    if ($LASTEXITCODE -eq 0) { break }
    if ($try -eq 4) { throw "the download of $name failed" }
    Start-Sleep -Seconds 15
  } }
  $want = ((Get-Content -LiteralPath "$path.sha256" -Raw).Trim() -split '\s+')[0]
  $is = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
  $sig = Get-AuthenticodeSignature -LiteralPath $path
  if ($is -ne $want -or $sig.Status -ne 'Valid') { throw "${name}: sha256 $is, want $want, signature $($sig.Status)" }
  # What it puts at roomlerd.exe's path, taken out without an install.
  $image = Join-Path $dir 'image'
  $p = Start-Process msiexec.exe -ArgumentList "/a `"$path`" /qn TARGETDIR=`"$image`"" -PassThru -Wait
  $exe = Get-ChildItem -LiteralPath $image -Recurse -Filter roomlerd.exe | Select-Object -First 1
  if (-not $exe) { throw "${name}: no roomlerd.exe taken out (msiexec /a exited $($p.ExitCode))" }
  $script:payload["$version-$flavour"] = (Get-FileHash -LiteralPath $exe.FullName).Hash
  Remove-Item -LiteralPath $image -Recurse -Force
  $script:called[$version] = "$(if ($env:BUILD_VERSION -eq $version) { 'test build of part 1' } else { "published 0.4.$version" }) [$($is.Substring(0, 12).ToLowerInvariant())]"
  Write-Host "PACKAGE $name is the $($called[$version])$(if ($env:BUILD_VERSION -eq $version) { ", from run $env:BUILD_RUN" }), sha256 $($is.ToLowerInvariant()), signature valid; its roomlerd.exe sha256 $($script:payload["$version-$flavour"].Substring(0,12))"
  $path
}
$payload = @{}
$called = @{}

# Everything that waits for the next start, whosever it is.
$bootKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager'
$lists = 'PendingFileRenameOperations', 'PendingFileRenameOperations2'
function Get-AllPending {
  $sm = Get-Item $bootKey
  foreach ($name in $lists) {
    $ops = [string[]]@($sm.GetValue($name) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $ops.Count; $i += 2) { "$($ops[$i]) -> $(if ($ops[$i + 1]) { $ops[$i + 1] } else { '(delete)' })" }
  }
}
$asFound = @{}
foreach ($name in $lists) { $asFound[$name] = (Get-Item $bootKey).GetValue($name) }
function Restore-Lists {
  foreach ($name in $lists) {
    if ($null -ne $asFound[$name]) { Set-ItemProperty -LiteralPath $bootKey -Name $name -Value ([string[]]$asFound[$name]) -Type MultiString }
    else { Remove-ItemProperty -LiteralPath $bootKey -Name $name -ErrorAction SilentlyContinue }
  }
}

# msiexec without windows, for the steps around a cell. 0 and 3010 are ends.
function Invoke-Quiet([string]$label, [string]$arguments, [switch]$Limited) {
  $log = Join-Path $raw "$label.log"
  $line = "$arguments /qn /norestart /l*v `"$log`""
  $p = if ($Limited) { Start-Process -FilePath $tools -ArgumentList "limited 280 `"msiexec.exe $($line -replace '"', '\"')`"" -PassThru } else { Start-Process msiexec.exe -ArgumentList $line -PassThru }
  $null = $p.Handle
  if (-not $p.WaitForExit(290000)) { $p.Kill(); throw "${label}: msiexec did not end within 290 s" }
  if ($p.ExitCode -notin 0, 3010) { Get-Content -LiteralPath $log -Tail 40 -ErrorAction SilentlyContinue | Out-Host; throw "${label}: msiexec exited $($p.ExitCode)" }
  $p.ExitCode
}
function Start-Helper([string]$flag, [string]$arguments) {
  Remove-Item -LiteralPath $flag, "$flag.stop" -Force -ErrorAction SilentlyContinue
  $p = Start-Process -FilePath $tools -ArgumentList $arguments -PassThru
  $null = $p.Handle
  foreach ($i in 1..200) { if ((Test-Path -LiteralPath $flag) -or $p.HasExited) { break }; Start-Sleep -Milliseconds 50 }
  if (-not (Test-Path -LiteralPath $flag)) { throw "the helper did not start: $arguments" }
  [pscustomobject]@{ P = $p; Flag = $flag }
}
function Stop-Helper($h) {
  if (-not $h) { return }
  Set-Content -LiteralPath "$($h.Flag).stop" -Value 'stop'
  if (-not $h.P.WaitForExit(15000)) { $h.P.Kill() }
}

# How the old roomlerd.exe went, by the package's log. Windows Installer moves the file aside.
# Where somebody keeps it from that it copies the file, some 30 ms, and then deletes it. Only
# where it is kept from that too, the delete is left to the next start (Info 1903). So one
# line tells that somebody was in the way, even where nothing came of it.
function Get-Removal([string[]]$lines) {
  $in = $false; $refused = $false; $seen = $false
  foreach ($l in $lines) {
    if ($l -match 'Executing op: FileRemove\(,FileName=roomlerd\.exe') { $in = $true; $seen = $true; continue }
    if ($in -and $l -match 'Executing op: ') { break }
    if ($in -and $l -match 'Using source file security for destination') { $refused = $true }
  }
  if (-not $seen) { 'not seen' } elseif (-not $refused) { 'moved' } elseif ($lines -match 'Info 1903\..*Deleting file .*\\Roomler\\roomlerd\.exe\.') { 'left to the next start' } else { 'refused, then removed' }
}
function Get-OurLines([string[]]$lines) { @($lines | Where-Object { $_ -match 'roomler_msi_ca: ' } | ForEach-Object { $_ -replace '^.*?roomler_msi_ca: ', '' }) }
$results = [System.Collections.Generic.List[object]]::new()
