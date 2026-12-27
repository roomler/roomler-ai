# One build of the per-user package over published ones: from the last release and from one
# much older, in the package's own folder and in one chosen by hand, on one account and on
# two, and then each account's uninstall. And the way out of an uninstall that failed for
# good (#5348).
#
# The much older one is 0.4.189: from before the launcher (#3292), a task for each account
# (#3801) and the name "Roomler" (FR-133). 0.4.262 takes no folder, so the last one that
# does, 0.4.261, stands for it there.
#
# $Build is installed as it is. Runs on a throwaway Windows computer, as an administrator,
# with no Roomler product installed, and needs $env:INSTALLER_RUN and $env:PM_CELLS.
param([Parameter(Mandatory)][string]$Build)
. $env:INSTALLER_RUN
. $env:PM_CELLS
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "$env:SystemDrive\smoke-matrix"
New-Item -ItemType Directory -Path $share -Force | Out-Null
$branch = $Build
$issue = 'the per-user package over published ones'
. "$PSScriptRoot\per-user.ps1"
$version = Get-MsiValue $Build "SELECT ``Value`` FROM ``Property`` WHERE ``Property``='ProductVersion'"
Write-Host "the build under test: $(Split-Path $Build -Leaf), version $version, sha256 $((Get-FileHash -LiteralPath $Build).Hash.ToLowerInvariant())"
if ([version]$version -le [version]'0.4.262') { throw 'the build is no newer than 0.4.262, so no cell here would be an update' }

$policyWas = Enable-UserInstalls
Disable-RestartManager
$new = Join-Path $share 'new.msi'
Copy-Item -LiteralPath $Build -Destination $new -Force
$old = @{}
foreach ($v in '0.4.189', '0.4.261', '0.4.262') { $old[$v] = Save-Published $v }
# The versions Windows has registered for the account: $want, and nothing else.
function Test-Registered([string]$label, $state, [string[]]$want) {
  if (($state.Records.Versions -join ',') -ne ($want -join ',')) { Add-Wrong "${label}: registered are '$($state.Records.Versions -join ', ')', want '$($want -join ', ')'" }
}
try {
  $who = New-Person 'smoke-sums'
  $state = Invoke-TheirMsi $who 'sums-new' '/i' $new ''
  if ($state.Exit -ne 0 -or -not $state.Sum) { throw "sums-new: exited $($state.Exit)" }
  $sum = $state.Sum
  $wantValues[$sum] = @($state.Values)
  $registered = @($state.Records.Versions)
  Uninstall $who 'sums-new-out' $new

  foreach ($row in @('0.4.262', $false), @('0.4.189', $false), @('0.4.261', $true), @('0.4.189', $true)) {
    $from, $chosen = $row
    foreach ($accounts in 1, 2) {
      $where = if ($chosen) { 'a folder chosen by hand' } else { 'its own folder' }
      Invoke-Cell "$from in $where, $accounts account(s)" {
        $people = @(if ($accounts -eq 1) { New-One } else { New-Pair })
        $name = "$from-$(if ($chosen) { 'chosen' } else { 'own' })"
        foreach ($one in $people) {
          $label = "$name-1-$($one.Name)"
          $folder = "$env:SystemDrive\Users\$($one.Name)\tools\Roomler"
          $state = Invoke-TheirMsi $one $label '/i' $old[$from] $(if ($chosen) { "APPLICATIONFOLDER=$folder" } else { '' })
          $there = if ($chosen) { @($state.Path) -contains "$folder\" } else { $state.Names -contains 'roomlerd.exe' }
          if ($state.Exit -ne 0 -or -not $there) { throw "${label}: exited $($state.Exit), PATH '$($state.Path)': this cell proves nothing" }
        }
        foreach ($one in $people) {
          $label = "$name-2-$($one.Name)"
          $state = Update $one $label $new $sum
          Test-Registered $label $state $registered
          $folder = "$env:SystemDrive\Users\$($one.Name)\tools\Roomler"
          if (Test-Path -LiteralPath $folder) { Add-Wrong "${label}: $folder is still there, with '$((Get-ChildItem -LiteralPath $folder -Force).Name -join ', ')'" }
        }
        foreach ($one in $people) {
          $label = "$name-3-$($one.Name)"
          $state = Invoke-TheirMsi $one $label '/x' $new ''
          Test-Gone $label $state
          Test-Registered $label $state @()
        }
      }
    }
  }

  Invoke-Cell 'an uninstall that failed for good, then this build over it, then its uninstall' {
    $a, $b = New-Pair
    foreach ($one in $a, $b) {
      $state = Invoke-TheirMsi $one "stuck-1-$($one.Name)" '/i' $old['0.4.262'] ''
      if ($state.Exit -ne 0) { throw "stuck-1-$($one.Name): exited $($state.Exit): this cell proves nothing" }
    }
    Uninstall $b 'stuck-2-b-out' $old['0.4.262']
    $state = Invoke-TheirMsi $a 'stuck-3-a-stuck' '/x' $old['0.4.262'] ''
    if ($state.Exit -ne 1603 -or $state.Records.Versions) { throw "stuck-3-a-stuck: exited $($state.Exit), registered '$($state.Records.Versions)': this cell proves nothing" }
    $state = Update $a 'stuck-4-this-build' $new $sum
    Test-Registered 'stuck-4-this-build' $state $registered
    $state = Invoke-TheirMsi $a 'stuck-5-out' '/x' $new ''
    Test-Gone 'stuck-5-out' $state
    Test-Registered 'stuck-5-out' $state @()
  }
} finally {
  Restore-UserInstalls $policyWas
}
Complete-Cells 'every update was whole, and every uninstall took everything along'
