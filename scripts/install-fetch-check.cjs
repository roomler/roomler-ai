// SPDX-License-Identifier: MPL-2.0
//
// #3509 — what the install scripts do when a download fails: the REAL functions
// of scripts/install.sh (`fetch`, `download`, `verify_sha256`) and of
// scripts/install.ps1 (`Get-Remote`, `Assert-Sha256`), cut out of the scripts
// and run against a server on 127.0.0.1 that answers a kept 504, a body cut
// part-way, a 404 and so on. The rest of either script never runs, so nothing
// is installed and nothing outside this machine is asked.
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
  ['nobody listens', null, [], /\/x: .*\(tries: 3\)/],
  ['a retry that brings other bytes is refused', '/kept-other', ['/kept-other', '/kept-other?retry=N-2', '/other'], /sha256 mismatch/],
]

// The functions as the script defines them: each starts and ends in column 0.
function shellFunctions(file) {
  const text = fs.readFileSync(file, 'utf8').replace(/\r\n/g, '\n')
  const get = n => (text.match(new RegExp(`^${n}\\(\\) +\\{(?:.*\\}$|[^]*?\\n\\}$)`, 'm')) || [''])[0]
  if (!get('download')) throw new Error(`no download() in ${file}`)
  return ['say', 'warn', 'fetch', 'download', 'verify_sha256'].map(get).join('\n')
}
const shDriver = file => `${shellFunctions(file)}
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
    if ($f.Name -in 'Say', 'Warn', 'Get-Sha256Hex', 'Assert-Sha256', 'Get-Remote') { . ([scriptblock]::Create($f.Extent.Text)) }
}
function Start-Sleep([int]$Seconds) { Write-Host "slept $Seconds" }
try {
    Get-Remote $Url $Out $Size
    Assert-Sha256 -File $Out -Digest $Digest
} catch { Write-Host "error: $_"; exit 1 }
`

function run(cmd, argv) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, argv, { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''
    const timer = setTimeout(() => child.kill(), 90000)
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
  for (const shell of shells) {
    const isPs = shell === 'powershell' || shell === 'pwsh'
    const driver = path.join(dir, isPs ? 'driver.ps1' : 'driver.sh')
    fs.writeFileSync(driver, isPs ? psDriver : shDriver(files.sh))
    for (const [name, address, asked, words] of cases) {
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
      console.log(`${wrong.length ? 'FAIL' : 'ok  '}  ${shell}: ${name}${wrong.length ? ': ' + wrong.join('; ') : ''}`)
      if (wrong.length) { failed++; console.log(r.out.trim().replace(/^/gm, '        ')) }
    }
  }
  server.closeAllConnections()
  server.close()
  fs.rmSync(dir, { recursive: true, force: true })
  console.log(failed ? `${failed} case(s) failed` : `all ${shells.length * cases.length} cases passed`)
  process.exit(failed ? 1 : 0)
}
main().catch(e => { console.error(e); process.exit(2) })
