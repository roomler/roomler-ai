# #4180 - scripts/install.ps1 with its output redirected inside Windows PowerShell
# 5.1 (*> on the script). There, what a program writes to stderr is an error record
# while the output is redirected, and under $ErrorActionPreference = 'Stop' the first
# one ended the script. `enroll --machine-global` writes a note there, so a good
# enrollment read as a failed install, and the service kept running unenrolled.
#
# The script is the one in this checkout, the MSIs are this job's own, and the
# server is this file's: it answers the two requests a -SkipDesktop install makes.
# Runs on a throwaway Windows runner, as an administrator, after the step that
# builds the MSIs (FR-133), and leaves no Roomler product behind.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
. $env:INSTALLER_RUN
$logDir = Join-Path $env:RUNNER_TEMP 'msi-logs'
$built = Join-Path $env:RUNNER_TEMP 'fr133'
$www = Join-Path $env:RUNNER_TEMP 'smoke-captured'
New-Item -ItemType Directory -Path $www, $logDir -Force | Out-Null
$wrong = @()
function Add-Wrong([string]$what) { $script:wrong += $what; Write-Host "::error title=#4180, install.ps1 with its output captured::$what" }

# The file name carries the version the installed roomlerd.exe names, as a release's
# does: the script compares the two.
$version = ((& .\target\release\roomlerd.exe --version | Out-String).Trim() -split '\s+')[-1]
foreach ($flavour in 'perMachine', 'perUser') {
  $msi = @(Get-ChildItem (Join-Path $built "branch-*-$($flavour.ToLower()).msi"))
  if ($msi.Count -ne 1) { throw "want one $flavour MSI from the step before, found $($msi.Count)" }
  $name = "roomlerd-$version-$flavour-x86_64-pc-windows-msvc.msi"
  Copy-Item -LiteralPath $msi[0].FullName -Destination (Join-Path $www $name) -Force
  @{ filename = $name; uri = "/$name"; digest = 'sha256:' + (Get-FileHash -LiteralPath $msi[0].FullName -Algorithm SHA256).Hash.ToLowerInvariant() } |
    ConvertTo-Json | Set-Content -LiteralPath (Join-Path $www "$($flavour.ToLower()).json") -Encoding utf8NoBOM
}

# A token is good once, as the server's are.
$port = 18123
$server = "http://127.0.0.1:$port"
@'
import http.server, json, os, re, sys
spent = set()
class H(http.server.BaseHTTPRequestHandler):
    def answer(self, code, body, kind='application/json'):
        self.send_response(code)
        self.send_header('Content-Type', kind)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        path = self.path.split('?')[0]
        flavour = re.fullmatch(r'/api/agent/installer/(permachine|peruser)/health', path)
        name = flavour.group(1) + '.json' if flavour else os.path.basename(path)
        file = os.path.join(sys.argv[2], name)
        if not name or not os.path.isfile(file):
            return self.answer(404, b'{}')
        with open(file, 'rb') as f:
            self.answer(200, f.read(), 'application/json' if flavour else 'application/octet-stream')
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get('Content-Length', 0))))
        token = body.get('enrollment_token', '')
        if self.path != '/api/agent/enroll' or not token.startswith('smoke-good') or token in spent:
            return self.answer(401, b'{"error":"the enrollment token was already used"}')
        spent.add(token)
        open(os.path.join(sys.argv[2], 'enrolled'), 'w').close()
        self.answer(200, json.dumps({'agent_id': 'a' * 24, 'tenant_id': 'b' * 24, 'agent_token': 'smoke'}).encode())
http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), H).serve_forever()
'@ | Set-Content -LiteralPath (Join-Path $env:RUNNER_TEMP 'smoke-captured.py') -Encoding ascii

# One run of the script by a caller that captures every stream of it. What the caller
# sees: the exit code, the log it captured, and what its own shell printed.
function Invoke-Captured([string]$label, [string]$arguments) {
  $log = Join-Path $logDir "$label.captured.log"
  $base = Join-Path $logDir $label
  Remove-Item -LiteralPath $log -Force -ErrorAction SilentlyContinue
  $exit = 0
  try {
    Invoke-Installer -Label "${label}: install.ps1, captured" -FilePath 'powershell.exe' -Output $base -NoAnnotation -Tail 0 `
      -Arguments "-NoProfile -ExecutionPolicy Bypass -Command `"& '.\scripts\install.ps1' -Server $server -SkipDesktop $arguments *> '$log'`""
  } catch {
    if ($_.Exception.Message -notmatch ' exited (\d+)\b') { throw }
    $exit = [int]$Matches[1]
  }
  $captured = if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log -Raw } else { '' }
  $shell = @("$base.out.log", "$base.err.log" | Where-Object { Test-Path -LiteralPath $_ } | ForEach-Object { Get-Content -LiteralPath $_ -Raw }) -join "`n"
  "$captured`n--- the caller's own shell ---`n$shell" -split "`r?`n" | ForEach-Object { Write-Host "  $label | $_" }
  [pscustomobject]@{ Exit = $exit; Text = "$captured`n$shell"; Done = $captured -match '(?m)^==> done\.\s*$' }
}

$feed = Start-Process python -ArgumentList "`"$(Join-Path $env:RUNNER_TEMP 'smoke-captured.py')`"", "$port", "`"$www`"" -PassThru -WindowStyle Hidden
try {
  foreach ($i in 1..40) {
    try { $null = Invoke-WebRequest "$server/api/agent/installer/permachine/health" -TimeoutSec 5; break }
    catch { if ($i -eq 40) { throw "the server of this step does not answer: $($_.Exception.Message)" }; Start-Sleep -Milliseconds 500 }
  }

  # 1. The default role, a good token: the install ends as one that worked.
  $r = Invoke-Captured 'captured-1-good' '-Role daemon-system -Token smoke-good-1'
  if ($r.Text -notmatch 'Enrollment successful') { throw 'captured-1-good: roomlerd did not enroll, so this cell proves nothing' }
  if ($r.Exit -ne 0) { Add-Wrong "captured-1-good: a good enrollment ended the script with exit $($r.Exit), want 0" }
  if (-not $r.Done) { Add-Wrong 'captured-1-good: the script did not reach its last line, done.' }
  # The note is what stood in the way, and a person at a console needs it.
  if ($r.Text -notmatch 'NOTE') { Add-Wrong "captured-1-good: roomlerd's note is not in the captured output, so this cell no longer tests it" }
  $enrolled = (Get-Item -LiteralPath (Join-Path $www 'enrolled')).LastWriteTime
  $svc = Get-CimInstance Win32_Service -Filter "Name='Roomler'" -OperationTimeoutSec 30
  $p = if ($svc.ProcessId) { Get-CimInstance Win32_Process -Filter "ProcessId=$($svc.ProcessId)" -OperationTimeoutSec 30 }
  Write-Host "captured-1-good: enrolled at $($enrolled.ToString('HH:mm:ss.fff')); the service is $($svc.State), its process from $(if ($p) { $p.CreationDate.ToString('HH:mm:ss.fff') })"
  if (-not $p -or $p.CreationDate -lt $enrolled) { Add-Wrong 'captured-1-good: the service was not started again after the enrollment, so it runs without it' }

  # 2. The same token again: the install fails, and names the exit code of the enroll.
  $r = Invoke-Captured 'captured-2-spent' '-Role daemon-system -Token smoke-good-1'
  if ($r.Exit -eq 0 -or $r.Done) { Add-Wrong "captured-2-spent: a refused enrollment ended as an install that worked (exit $($r.Exit))" }
  if ($r.Text -notmatch 'enrollment failed \(exit [1-9]\d*\)') { Add-Wrong 'captured-2-spent: the error does not carry the exit code of the enroll' }
  Invoke-Msi '/x' (Join-Path $www "roomlerd-$version-perMachine-x86_64-pc-windows-msvc.msi") (Join-Path $logDir 'captured-permachine-uninstall.log') ''

  # 3. The per-user role, whose last step is a second run of roomlerd.
  $r = Invoke-Captured 'captured-3-per-user' '-Role daemon-user -AllowElevated -Token smoke-good-3'
  if ($r.Exit -ne 0 -or -not $r.Done) { Add-Wrong "captured-3-per-user: a good enrollment ended with exit $($r.Exit), and done. $(if ($r.Done) { 'was' } else { 'was not' }) printed" }
  Invoke-Msi '/x' (Join-Path $www "roomlerd-$version-perUser-x86_64-pc-windows-msvc.msi") (Join-Path $logDir 'captured-peruser-uninstall.log') ''
} finally {
  Stop-Process -Id $feed.Id -Force -ErrorAction SilentlyContinue
}
if ($wrong) { throw "#4180: $($wrong -join ' | ')" }
Write-Host 'OK: with its output captured, install.ps1 ends as its enrollment did'
