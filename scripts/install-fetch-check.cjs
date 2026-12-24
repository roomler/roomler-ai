// SPDX-License-Identifier: MPL-2.0
//
// #3509 — what the install scripts do when a download fails: the REAL functions
// of scripts/install.sh (`fetch`, `download`, `verify_sha256`) and of
// scripts/install.ps1 (`Get-Remote`, `Assert-Sha256`), cut out of the scripts
// and run against a server on 127.0.0.1 that answers a kept 504, a body cut
// part-way, a 404 and so on. The rest of either script never runs, so nothing
// is installed and nothing outside this machine is asked.
//
// The check now reads the callers too, from the scripts' text: each download is
// made by those functions and its bytes are checked in the next statement. And on
// Windows it runs install.ps1's Ensure-VcRuntime over four files, with stand-ins
// for the download and for the start: only the one Microsoft signed is started.
//
// Usage: node scripts/install-fetch-check.cjs [SHELL ...] [--sh FILE] [--ps1 FILE]
//   SHELL  dash, bash (in POSIX mode), powershell (Windows PowerShell 5.1) or
//          pwsh. Default: powershell and pwsh on Windows, dash and bash elsewhere.
//   --sh, --ps1  the script to read. Default: the repo's. One from before #3509
//          shows how it behaved: git show <commit>:scripts/install.sh > /tmp/old.sh
//
// What it cannot show: GitHub's edge itself, and a TLS connection cut part-way.
'use strict'
const fs = require('fs')
const http = require('http')
const os = require('os')
const path = require('path')
const { spawn } = require('child_process')
const { createHash } = require('crypto')

const args = process.argv.slice(2)
const files = { sh: path.join(__dirname, 'install.sh'), ps1: path.join(__dirname, 'install.ps1') }
const shells = []
while (args.length) {
  const a = args.shift()
  if (a === '--sh' || a === '--ps1') files[a.slice(2)] = args.shift()
  else if (['dash', 'bash', 'powershell', 'pwsh'].includes(a)) shells.push(a)
  else { console.error(`unknown argument: ${a}`); process.exit(2) }
}
if (!shells.length) shells.push(...(process.platform === 'win32' ? ['powershell', 'pwsh'] : ['dash', 'bash']))

const WHOLE = Buffer.alloc(300000, 'roomler ')
const OTHER = Buffer.alloc(300000, 'another ')
const digest = 'sha256:' + createHash('sha256').update(WHOLE).digest('hex')

// The server. `seen` is what one case asked, in order.
let seen = []
const send = (res, body) => { res.writeHead(200, { 'content-length': body.length }); res.end(body) }
const cut = res => {
  res.writeHead(200, { 'content-length': WHOLE.length })
  res.write(WHOLE.subarray(0, 100000), () => setTimeout(() => res.destroy(), 50))
}
const fail = (res, status) => { res.writeHead(status); res.end('no') }
const server = http.createServer((req, res) => {
  seen.push(req.url)
  const [p, query] = req.url.split('?')
  const first = seen.length === 1
  switch (p) {
    case '/whole': return send(res, WHOLE)
    case '/other': return send(res, OTHER)
    // GitHub's edge on 2026-11-05: a 504 kept for one exact address, while the
    // same address with any query was redirected to the file.
    case '/kept': case '/kept-other':
      if (!query) return fail(res, 504)
      res.writeHead(302, { location: p === '/kept' ? '/whole' : '/other' })
      return res.end()
    case '/cut-once': return first ? cut(res) : send(res, WHOLE)
    case '/cut': return cut(res)
    case '/busy-once': return first ? fail(res, 503) : send(res, WHOLE)
    case '/504': return fail(res, 504)
    // Taken and never answered; and one that takes longer than the time limit,
    // but never pauses for as long as it.
    case '/silent': return
    case '/slow': {
      res.writeHead(200, { 'content-length': WHOLE.length })
      let at = 0
      const tick = setInterval(() => {
        res.write(WHOLE.subarray(at, at += 50000))
        if (at >= WHOLE.length) { clearInterval(tick); res.end() }
      }, 800)
      return
    }
    default: return fail(res, 404)
  }
})

// name, address, the requests expected, and the words a failure must say.
const cases = [
  ['a whole file', '/whole', ['/whole']],
  ['a 504 kept for the exact address', '/kept', ['/kept', '/kept?retry=N-2', '/whole']],
  ['a body cut once', '/cut-once', ['/cut-once', '/cut-once?retry=N-2']],
  ['an address with a query keeps it', '/busy-once?version=latest', ['/busy-once?version=latest', '/busy-once?version=latest']],
  ['a body cut every time', '/cut', ['/cut', '/cut?retry=N-2', '/cut?retry=N-3'], /\/cut: .*\(tries: 3\)/],
  ['a 504 every time', '/504', ['/504', '/504?retry=N-2', '/504?retry=N-3'], /\/504: the server answered 504 \(tries: 3\)/],
  ['a 404 is final at once', '/none', ['/none'], /\/none: the server answered 404 \(tries: 1\)/],
  ['a server that never answers', '/silent', ['/silent', '/silent?retry=N-2', '/silent?retry=N-3'], /\/silent: .*\(tries: 3\)/],
  ['a slow body is not cut', '/slow', ['/slow']],
  ['nobody listens', null, [], /\/x: .*\(tries: 3\)/],
  ['a retry that brings other bytes is refused', '/kept-other', ['/kept-other', '/kept-other?retry=N-2', '/other'], /sha256 mismatch/],
]

// What the time limit of a silent server is here, in seconds.
const LIMIT = 2
// curl 8.7 (macOS) over HTTP/2: any 4xx or 5xx ends 56, where another ends 22.
const http2Curl = `curl() { command curl "$@" || { c=$?; [ $c != 22 ] || c=56; return $c; }; }`

// The functions as the script defines them: each starts and ends in column 0.
function shellFunctions(file) {
  const text = fs.readFileSync(file, 'utf8').replace(/\r\n/g, '\n')
  const get = n => (text.match(new RegExp(`^${n}\\(\\) +\\{(?:.*\\}$|[^]*?\\n\\}$)`, 'm')) || [''])[0]
  if (!get('download')) throw new Error(`no download() in ${file}`)
  return ['say', 'warn', 'fetch', 'download', 'verify_sha256'].map(get).join('\n')
    .replace(/--speed-time 120\b/g, `--speed-time ${LIMIT}`)
}
const shDriver = (file, curl) => `${shellFunctions(file)}
${curl}
sleep() { echo "slept $1"; }
DIGEST_REQUIRED=1
set -eu
download "$1" "$2"
verify_sha256 "$2" "$3"
`
const psDriver = `param([string]$Script, [string]$Url, [string]$Out, [string]$Digest, [long]$Size)
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($Script, [ref]$null, [ref]$null)
$fns = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $true)
# A script from before #3509: one plain download.
function Get-Remote([string]$Uri, [string]$OutFile, [long]$Size) { Invoke-WebRequest -UseBasicParsing $Uri -OutFile $OutFile }
foreach ($f in $fns) {
    if ($f.Name -in 'Say', 'Warn', 'Get-Sha256Hex', 'Assert-Sha256', 'Get-Remote') {
        . ([scriptblock]::Create(($f.Extent.Text -replace '-TimeoutSec 120 ', '-TimeoutSec ${LIMIT} ')))
    }
}
function Start-Sleep([int]$Seconds) { Write-Host "slept $Seconds" }
try {
    Get-Remote $Url $Out $Size
    Assert-Sha256 -File $Out -Digest $Digest
} catch { Write-Host "error: $_"; exit 1 }
`

// Ensure-VcRuntime as the script defines it, on a machine that lacks the runtime:
// $File is what the download brings, and a start is only written down.
const vcDriver = `param([string]$Script, [string]$File, [string]$Stage)
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($Script, [ref]$null, [ref]$null)
$fns = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $true)
foreach ($f in $fns) {
    if ($f.Name -in 'Say', 'Warn', 'Assert-Microsoft', 'Ensure-VcRuntime') { . ([scriptblock]::Create($f.Extent.Text)) }
}
function Test-Path { $false }
function Test-Elevated { $true }
function Get-Remote([string]$Uri, [string]$OutFile) { Copy-Item -LiteralPath $File $OutFile }
function Start-Process([string]$FilePath) { Write-Host 'started'; [pscustomobject]@{ ExitCode = 0 } }
try { Ensure-VcRuntime } catch { Write-Host "error: $_"; exit 1 }
`

async function vcRuntime(shell, dir) {
  const driver = path.join(dir, 'vc.ps1')
  fs.writeFileSync(driver, vcDriver)
  const file = n => path.join(dir, n)
  // PowerShell 7 carries Microsoft's signature, and node its own maker's. Both
  // are only read.
  const pwsh = (process.env.PATH || '').split(path.delimiter).map(d => path.join(d, 'pwsh.exe'))
    .find(f => { try { return fs.statSync(f).size > 0 } catch { return false } })
  if (!pwsh) throw new Error('no pwsh.exe on PATH to read a signature from')
  fs.copyFileSync(pwsh, file('whole.exe'))
  fs.writeFileSync(file('cut.exe'), fs.readFileSync(pwsh).subarray(0, 100000))
  fs.writeFileSync(file('page.exe'), '<html>sign in</html>')
  const out = []
  for (const [name, f, starts] of [
    ['a file Microsoft signed is started', file('whole.exe'), true],
    ['one that was cut is not', file('cut.exe'), false],
    ['one with no signature is not', file('page.exe'), false],
    ['one that another maker signed is not', process.execPath, false],
  ]) {
    const r = await run(shell, ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', driver,
      path.resolve(files.ps1), f, dir])
    const wrong = []
    if ((r.code === 0) !== starts) wrong.push(`exit code ${r.code}`)
    if (/^started/m.test(r.out) !== starts) wrong.push(starts ? 'it was not started' : 'it was started')
    if (!starts && !/valid signature/.test(r.out.replace(/\r?\n/g, ''))) wrong.push('no words on its signature')
    out.push([`the C++ runtime: ${name}`, wrong, r.out])
  }
  return out
}

// The callers, from the script's text without its comments. Each entry is a name
// and what is wrong.
function callers(kind) {
  const lines = fs.readFileSync(files[kind], 'utf8').split(/\r?\n/).map(l => l.trim()).filter(l => l && !l.startsWith('#'))
  const wrong = []
  let checked = 0
  let fetchers = 0
  lines.forEach((line, i) => {
    const next = lines[i + 1] || ''
    if (kind === 'sh') {
      if (/(^|\$\(|[;&|] *)curl /.test(line)) fetchers++
      let m = line.match(/\bfetch "[^"]+" (\S+?);?( |$)/)
      if (m && !['"$releases"', '"$manifest"', '"$out"'].includes(m[1])) wrong.push(`not through download: ${line}`)
      m = line.match(/^download "[^"]+" ("\$\w+")/)
      if (!m && /(^|[;&|!] *)download /.test(line)) wrong.push(`a download in another shape: ${line}`)
      if (!m) return
      if (next.startsWith(`verify_sha256 ${m[1]} "$`)) checked++
      else wrong.push(`no digest check after: ${line}`)
    } else {
      if (/Invoke-(WebRequest|RestMethod)|DownloadFile|Start-BitsTransfer/.test(line)) fetchers++
      if (!/\bGet-Remote /.test(line) || /^function /.test(line) || /^\$\w+ = Get-Remote "[^"]+"$/.test(line)) return
      if (/^Get-Remote 'https:\/\/aka\.ms\/\S+' \$redist$/.test(line)) {
        if (next === 'Assert-Microsoft $redist') checked++
        else wrong.push(`no publisher check after: ${line}`)
        return
      }
      const m = line.match(/^Get-Remote .+ (\$\w+) (\$\w+)\.size$/)
      if (!m) wrong.push(`without the size the server names: ${line}`)
      else if (next === `Assert-Sha256 -File ${m[1]} -Digest ${m[2]}.digest`) checked++
      else wrong.push(`no digest check after: ${line}`)
    }
  })
  // The daemon's package on Linux and on a Mac, the CLI's and the companion's;
  // the MSI, the companion, the CLI's archive and the C++ runtime.
  if (checked !== 4) wrong.push(`${checked} checked downloads, not 4`)
  // curl in `fetch` alone; one call for a file and one for JSON in Get-Remote.
  if (fetchers !== (kind === 'sh' ? 1 : 2)) wrong.push(`${fetchers} lines ask a server`)
  return wrong
}

function run(cmd, argv) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, argv, { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''
    // The connections too: a curl that outlives its killed shell holds the pipes.
    const timer = setTimeout(() => { child.kill(); server.closeAllConnections() }, 60000)
    child.stdout.on('data', d => { out += d })
    child.stderr.on('data', d => { out += d })
    child.on('error', reject)
    child.on('close', code => { clearTimeout(timer); resolve({ code, out }) })
  })
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'install-fetch-'))
  await new Promise(r => server.listen(0, '127.0.0.1', r))
  const base = `http://127.0.0.1:${server.address().port}`
  // An address nobody listens on: a port that was just free.
  const gone = http.createServer()
  await new Promise(r => gone.listen(0, '127.0.0.1', r))
  const nobody = `http://127.0.0.1:${gone.address().port}/x`
  await new Promise(r => gone.close(r))

  let failed = 0
  let total = 0
  const report = (name, wrong, out) => {
    total++
    console.log(`${wrong.length ? 'FAIL' : 'ok  '}  ${name}${wrong.length ? ': ' + wrong.join('; ') : ''}`)
    if (wrong.length) { failed++; if (out) console.log(out.trim().replace(/^/gm, '        ')) }
  }
  const isPsShell = shell => shell === 'powershell' || shell === 'pwsh'
  for (const kind of new Set(shells.map(s => (isPsShell(s) ? 'ps1' : 'sh')))) {
    report(`install.${kind}: each file it downloads is checked by the next statement`, callers(kind))
  }
  for (const shell of shells) {
    const isPs = isPsShell(shell)
    const driver = path.join(dir, isPs ? 'driver.ps1' : 'driver.sh')
    // curl as it ends on a Mac: the same cases, the same words.
    const runs = isPs ? [['', '']] : [['', ''], [' (curl ends 56 for a 4xx or 5xx)', http2Curl]]
    for (const [how, curl] of runs) for (const [name, address, asked, words] of cases) {
      if (how && !/504|404|query/.test(name)) continue
      fs.writeFileSync(driver, isPs ? psDriver : shDriver(files.sh, curl))
      seen = []
      const url = address ? base + address : nobody
      // Forward slashes: sha256sum escapes a name that holds a backslash.
      const out = path.join(dir, `${shell}-file`).replace(/\\/g, '/')
      fs.rmSync(out, { force: true })
      const r = isPs
        ? await run(shell, ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', driver,
          path.resolve(files.ps1), url, out, digest, String(WHOLE.length)])
        : await run(shell, [...(shell === 'bash' ? ['--posix'] : []), driver, url, out, digest])
      const got = seen.map(u => u.replace(/retry=\d+-/, 'retry=N-'))
      const wrong = []
      if ((r.code === 0) !== !words) wrong.push(`exit code ${r.code}`)
      if (JSON.stringify(got) !== JSON.stringify(asked)) wrong.push(`asked ${got.join(', ') || 'nothing'}`)
      if (!words && !(fs.existsSync(out) && fs.readFileSync(out).equals(WHOLE))) wrong.push('the file is not whole')
      // PowerShell breaks a long line where its window ends.
      if (words && !words.test(r.out.replace(/\r?\n/g, ''))) wrong.push(`no ${words} in its words`)
      const slept = (r.out.match(/slept \d+/g) || []).join(',')
      const waits = words && /tries: 3/.test(words.source) ? 'slept 2,slept 5' : (asked.length > 1 ? 'slept 2' : '')
      if (slept !== waits) wrong.push(`waits: ${slept || 'none'}`)
      report(`${shell}: ${name}${how}`, wrong, r.out)
    }
    if (isPs && process.platform === 'win32') {
      for (const [name, wrong, out] of await vcRuntime(shell, dir)) report(`${shell}: ${name}`, wrong, out)
    }
  }
  server.closeAllConnections()
  server.close()
  fs.rmSync(dir, { recursive: true, force: true })
  console.log(failed ? `${failed} case(s) failed` : `all ${total} cases passed`)
  process.exit(failed ? 1 : 0)
}
main().catch(e => { console.error(e); process.exit(2) })
