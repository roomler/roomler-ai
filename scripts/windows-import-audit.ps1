# windows-import-audit.ps1 -- what a finished Windows program of ours asks the loader for.
#
#   pwsh scripts/windows-import-audit.ps1 -Dir target\release -Names roomlerd.exe,roomler-shim.exe,roomlerdw.exe -Control
#
# A program passes when each DLL in its import tables is a part of Windows, or
# lies beside it in the folder. Microsoft's C++ runtime never passes, beside it
# or not: our programs carry it inside (#5311, agents/roomlerd/build/own_runtime.rs).
#
# It reads the files and starts none. A runner has Microsoft's runtime package,
# so a program that lacks the runtime starts there all the same, and a check
# that starts it proves nothing about a fresh Windows.
#
# -Control then puts a program of its own in the place of the last name and wants
# it refused, for the runtime and for a DLL that nobody has. The folder is left as
# it was.
#
# Run on the built programs by release-agent.yml, on both MSIs' payloads there,
# and on a per-user install by installer-smoke.yml.
param(
    [Parameter(Mandatory)][string]$Dir,
    [string[]]$Names = @('roomlerd.exe', 'roomler.exe', 'roomlerdw.exe'),
    [switch]$Control
)
$ErrorActionPreference = 'Stop'
# One quoted comma-separated argument: a `pwsh <script>` call binds no array.
$Names = @($Names | ForEach-Object { $_ -split ',' } | Where-Object { $_ })

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vsRoot = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath; if ($LASTEXITCODE -ne 0) { throw "vswhere exited $LASTEXITCODE" }
$dumpbin = Get-ChildItem -Path "$vsRoot\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe" | Sort-Object FullName | Select-Object -Last 1
if (-not $dumpbin) { throw "dumpbin.exe not found under $vsRoot" }

# One line for each thing wrong with the programs in $Dir. `dumpbin /dependents`
# lists the delay-loaded DLLs too.
function Find-Problem([switch]$Quiet) {
    foreach ($name in $Names) {
        $path = Join-Path $Dir $name
        if (-not (Test-Path -LiteralPath $path)) { "$name is not there"; continue }
        $imports = @(& $dumpbin /dependents $path | Select-String -Pattern '^\s{4}(\S+\.dll)$' | ForEach-Object { $_.Matches[0].Groups[1].Value })
        if ($LASTEXITCODE -ne 0) { throw "dumpbin /dependents $path exited $LASTEXITCODE" }
        if ($imports.Count -eq 0) { "$name : dumpbin listed no imports, so nothing was read"; continue }
        if (-not $Quiet) { Write-Host "  $name asks for $($imports.Count) DLLs: $($imports -join ' ')" }
        foreach ($dll in $imports) {
            if ($dll -match '^(msvcp|vcruntime|vccorlib|concrt|vcomp|mfc|msvcr)\d') { "$name asks for $dll, Microsoft's C++ runtime, which it has to carry inside (#5311)"; continue }
            if ($dll -match '^(api-ms-win-|ext-ms-win-)') { continue }
            if (Test-Path -LiteralPath (Join-Path $Dir $dll)) { continue }
            if (Test-Path -LiteralPath (Join-Path $env:SystemRoot "System32\$dll")) { continue }
            "$name asks for $dll, which neither lies beside it nor comes with Windows"
        }
    }
}

$problems = @(Find-Problem)
if ($problems.Count -gt 0) {
    $problems | ForEach-Object { Write-Host "::error::$_" }
    exit 1
}
Write-Host "OK: what the $($Names.Count) programs in $Dir ask for comes with Windows or lies beside them, and none asks for Microsoft's C++ runtime"
if (-not $Control) { exit 0 }

# A gate that has only ever said OK may be unable to say anything else. rustc's
# own way to link leaves the runtime outside, as all of ours did before #5311.
$work = Join-Path ([IO.Path]::GetTempPath()) "import-audit-$PID"
New-Item -ItemType Directory -Path $work | Out-Null
$victim = Join-Path $Dir $Names[-1]; $aside = "$victim.aside"
try {
    @'
#[link(name = "roomler_absent", kind = "raw-dylib")]
unsafe extern "C" { fn nobody_has_this(); }
fn main() { unsafe { nobody_has_this() } }
'@ | Set-Content -LiteralPath "$work\plain.rs" -Encoding ascii
    rustc --edition 2024 -o "$work\plain.exe" "$work\plain.rs"; if ($LASTEXITCODE -ne 0) { throw "the control program did not build: rustc exited $LASTEXITCODE" }
    Move-Item -LiteralPath $victim $aside
    try {
        Copy-Item -LiteralPath "$work\plain.exe" $victim
        $said = @(Find-Problem -Quiet)
    } finally { Move-Item -LiteralPath $aside $victim -Force }
    foreach ($want in "Microsoft's C\+\+ runtime", 'roomler_absent\.dll, which neither') {
        if (-not ($said -match $want)) { Write-Host "::error::NEGATIVE CONTROL FAILED: the audit passed a program that it has to refuse ($want)"; exit 1 }
    }
    Write-Host "OK: the control is refused: $($said -join '; ')"
} finally { Remove-Item -Recurse -Force -LiteralPath $work }
exit 0
