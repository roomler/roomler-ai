# #5379: build the three small installers beside this file into $Out, for the test
# `on_the_real_installer` on GitHub's Windows runner.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$Here = $PSScriptRoot
$Found = { Get-Item 'C:\Program Files (x86)\WiX Toolset v3*\bin\candle.exe' -EA SilentlyContinue | Select-Object -First 1 }
$Candle = & $Found
if (-not $Candle) {
  choco install -y wixtoolset | Select-Object -Last 3
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  $Candle = & $Found
}
if (-not $Candle) { throw 'no WiX Toolset v3 on this computer' }
$Wix = $Candle.DirectoryName
New-Item -ItemType Directory -Force $Out | Out-Null
Set-Location $Out
rustc --edition 2021 -O -C target-feature=+crt-static "$Here\step.rs" -o step.dll
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
rustc --edition 2021 -O -C target-feature=+crt-static "$Here\program.rs" -o program.exe
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
'x' | Set-Content file.txt
foreach ($name in 'ours', 'program', 'other') {
  & "$Wix\candle.exe" -nologo -arch x64 "$Here\$name.wxs" -out "$name.wixobj"
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  # -sval: not validated, they are for the test alone.
  & "$Wix\light.exe" -nologo -sval "$name.wixobj" -out "$name.msi"
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
Get-Item ours.msi, program.msi, other.msi | Format-Table Name, Length
