# fetch-vendored-libvpl.ps1 -- Intel's dispatcher, built with Microsoft's C++
# runtime inside, into the vendored FFmpeg tree in the place of the tree's own.
#
#   pwsh scripts/fetch-vendored-libvpl.ps1 -Tree C:\ffmpeg-pin\installed\x64-windows-static-md
#
# roomlerd.exe links that runtime in (#5311, agents/roomlerd/build/own_runtime.rs),
# and the FFmpeg tree's lib\vpl.lib is built for the runtime's DLLs, so a link with
# it stops at LNK2038. vendor-libvpl-windows.yml builds the one that fits, from the
# same source. The rest of the tree is C and stays as it is.
#
# The bundle is taken by the sha256 of its archive, the pin below. Who changes the
# recipe builds another bundle, and gives it another name there (`BUNDLE`). The
# pinned one is taken until the new one is published and pinned here, so a release
# can be built all the time. A recipe that changed and kept the pinned name stops it:
# nobody could say any more what that name holds.
#
# -Check puts nothing anywhere and only asks all of this, as
# vendored-libvpl-pin.yml does on a pull request that changes the recipe or the pin.
#
# Used by release-agent.yml and by scripts/dev-ffmpeg-windows.ps1. `gh` has to be
# logged in, or GH_TOKEN set.
param(
    [Parameter(Mandatory, ParameterSetName = 'Tree')][string]$Tree,
    [Parameter(Mandatory, ParameterSetName = 'Check')][switch]$Check,
    [string]$Repo = 'roomler/roomler-ai'
)
$ErrorActionPreference = 'Stop'

$release = 'vendored-libvpl-2.17.0'
$asset = 'libvpl-2.17.0-win64-msvc-static-crt.zip'
$sha256 = 'NOT-PUBLISHED-YET'

if (-not $Check) {
    $target = Join-Path $Tree 'lib\vpl.lib'
    if (-not (Test-Path -LiteralPath $target)) { throw "$Tree has no lib\vpl.lib: it is not the vendored FFmpeg tree" }
}

$work = Join-Path ([IO.Path]::GetTempPath()) "libvpl-$PID"
New-Item -ItemType Directory -Path "$work\bundle" -Force | Out-Null
try {
    gh release download $release --repo $Repo --pattern $asset --dir $work
    if ($LASTEXITCODE -ne 0) { throw "could not download $asset from the release $release" }
    $got = (Get-FileHash -Algorithm SHA256 -LiteralPath "$work\$asset").Hash.ToLower()
    if ($got -ne $sha256) { throw "$asset has the sha256 $got, want $sha256" }
    Expand-Archive -LiteralPath "$work\$asset" -DestinationPath "$work\bundle"

    # `<value> <name>` a line, most values a hash. The recipe is hashed with LF line ends, as its
    # blob in git has them, whatever this checkout gave the file.
    $said = @{}
    foreach ($line in Get-Content -LiteralPath "$work\bundle\ROOMLER-SOURCE.txt") {
        $value, $name = $line.Trim() -split '\s+', 2
        if ($name) { $said[$name] = $value.ToLower() }
    }
    $name = 'vendor-libvpl-windows.yml'
    $text = [IO.File]::ReadAllText((Join-Path $PSScriptRoot "..\.github\workflows\$name")).Replace("`r`n", "`n")
    $recipe = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.UTF8Encoding]::new($false).GetBytes($text))).ToLower()
    if ($text -notmatch "(?m)^  BUNDLE: '([^']+)'$") { throw "$name does not say which bundle it builds (BUNDLE)" }
    $builds = "$($Matches[1]).zip"
    if ($said["recipe/$name"] -ne $recipe) {
        if ($builds -eq $asset) { throw "$name changed and still builds $asset, which another recipe built (it says $($said["recipe/$name"]), this checkout has $recipe): give BUNDLE a new name there" }
        Write-Host "::notice::$name now builds $builds, which waits to be published from master and pinned here. Until then $asset is taken, as before."
    }
    $lib = (Get-FileHash -Algorithm SHA256 -LiteralPath "$work\bundle\lib\vpl.lib").Hash.ToLower()
    if ($said['lib/vpl.lib'] -ne $lib) { throw "the bundle's vpl.lib is not the one its ROOMLER-SOURCE.txt names" }

    # A linker may not know what a newer compiler wrote, and the error it gives
    # names neither. rustc links with the default toolset of the newest Visual
    # Studio. A warning, because an older linker often does: the link decides.
    $vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $vs) { throw 'no Visual Studio with the C++ tools, so nothing here can link roomlerd.exe' }
    $linker = [version](Get-Content -LiteralPath "$vs\VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt" -Raw).Trim()
    $compiler = [version]$said['msvc-toolset']
    if (-not $compiler) { throw 'ROOMLER-SOURCE.txt does not say which MSVC toolset built the bundle' }
    if ($compiler -gt $linker) {
        Write-Host "::warning::vpl.lib was built with MSVC toolset $compiler, and this machine links with the older $linker. If the link of roomlerd.exe fails on a symbol it does not know, this is why: link with $compiler or later, or publish a bundle built with $linker."
    }

    if ($Check) { Write-Host "$asset of $release is good: its sha256 is the pinned one, and its vpl.lib is the one it names"; return }
    Copy-Item -LiteralPath "$work\bundle\lib\vpl.lib" $target -Force
    Write-Host "vpl.lib of $release is in place: $lib, built from libvpl commit $($said['libvpl-commit']) with MSVC toolset $compiler (this machine links with $linker)"
} finally { Remove-Item -Recurse -Force -LiteralPath $work }
