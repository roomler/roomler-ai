#!/usr/bin/env node
// console-child-crates.cjs — #3473: which crates of the daemon's Windows build start a program.
//
// WHY THIS EXISTS
//
//   The Windows service's worker has no console. A console program that such a process starts gets a
//   new console with a window, on the screen of whoever sits there, unless the start says
//   CREATE_NO_WINDOW. Our own code is held by the unit gate `console_gate.rs` (crates/agent-core). A
//   crate from the registry can start a program too, and no test of ours would open its window. So
//   each file of a crate that names a start has a row here that says why no window opens.
//
// WHAT IT READS
//
//   The crates that `cargo metadata` resolves for Windows with every feature on, from `roomlerd` and
//   `roomlerdw` down, over their normal dependencies: more than the released build has, never less.
//   Of each, every Rust and C source but its tests/, examples/, benches/ folders, its test.rs and
//   tests.rs, its build script and a folder whose name starts with a dot. Our own workspace members
//   are the unit gate's; our forks (crates/vendored/) are read here like any crate.
//
// WHAT IT REFUSES
//
//   - a file that names a start and has no row in ROWS, or names more of them than its row says;
//   - a row that names no such file any more, or too many of its starts.
//
//   It is a text check. A start under a name of its own (an import renamed, a function pointer) is
//   not seen, and neither is what a library without sources does (a video driver's).
//
// USAGE
//   node scripts/console-child-crates.cjs              # audit this repository; exit 1 on a fault
//   node scripts/console-child-crates.cjs --selftest   # plant each fault in a throwaway tree
//   node scripts/console-child-crates.cjs --list       # print each file that names a start

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFileSync } = require('child_process');

const ROOTS = ['roomlerd', 'roomlerdw'];

// These declare the system's calls and make none, or have a type of their own named Command.
const DECLARE = new Map([
  ['clap', "clap's own Command is a command line, not a program"],
  ['clap_builder', "clap's own Command"],
  ['clap_derive', "clap's own Command"],
  ['libc', 'declares the calls'],
  ['winapi', 'declares the calls'],
  ['windows', 'declares the calls'],
  ['windows-sys', 'declares the calls'],
]);

// [crate, file, how many starts it names, why no console window opens]
const ROWS = [
  ['if-addrs', 'src/lib.rs', 4, 'its tests'],
  ['libz-sys', 'zng/cc.rs', 1, 'its build script'],
  ['mongodb', 'src/runtime/process.rs', 1, 'compiled with the feature in-use-encryption alone, which nothing here turns on'],
  ['portable-atomic', 'src/imp/detect/aarch64_aa64reg.rs', 1, 'a test on an ARM computer'],
  ['portable-atomic', 'src/imp/detect/aarch64_apple.rs', 1, 'a test on a Mac'],
  ['portable-atomic', 'version.rs', 1, 'its build script'],
  ['russh', 'src/keys/mod.rs', 7, 'its tests'],
  ['rustc_version', 'src/lib.rs', 2, 'asks for the compiler, which build scripts do'],
  ['sysinfo', 'src/unix/apple/cpu.rs', 1, 'macOS'],
  ['sysinfo', 'src/windows/process.rs', 1, 'taskkill, with CREATE_NO_WINDOW; the daemon ends no process through it'],
  ['tokio', 'src/process/unix/pidfd_reaper.rs', 4, 'its tests, on Linux'],
  ['tun', 'src/run_command.rs', 1, 'called on macOS and FreeBSD alone'],
  ['webrtc-ice', 'src/agent/agent_gather.rs', 1, 'a test of our fork'],
  ['wintun-bindings', 'src/util.rs', 1, 'netsh, with CREATE_NO_WINDOW since our fork (console_gate.rs reads it too)'],
  ['wintun-bindings', 'src/verify_binary_signature.rs', 1, 'its tests'],
];

const CALLS = String.raw`\bCreateProcess\w*\s*\(|\bShellExecute\w*\s*\(|\bWinExec\s*\(`;
const RUST = new RegExp(String.raw`\bCommand\s*::\s*new\b|${CALLS}|\blibc\s*::\s*w?(system|popen|spawn\w*|exec\w*)\b`, 'g');
const C = new RegExp(String.raw`${CALLS}|\b_?w?(system|popen)\s*\(|\b_w?(spawn|exec)[lv]\w*\s*\(`, 'g');
const SOURCE = /\.(rs|c|cc|cpp|h|hpp|inl)$/;
const SKIP = /(^|\/)(\.[^/]+|tests?|examples|benches|integration_tests|test_bin)\/|(^|\/)(tests?|build)\.rs$/;

function walk(dir, out = []) {
  for (const f of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, f.name);
    if (f.isDirectory()) walk(p, out);
    else out.push(p);
  }
  return out;
}

/** The files of the crate in `dir` that name a start: [file, count]. A comment names none. */
function startsOf(dir) {
  const found = [];
  for (const file of walk(dir)) {
    const name = path.relative(dir, file).replace(/\\/g, '/');
    if (!SOURCE.test(name) || SKIP.test(name)) continue;
    const start = name.endsWith('.rs') ? RUST : C;
    let count = 0;
    for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
      const code = line.replace(/^\s*\*.*|(^|\s)\/[/*].*/, '');
      count += (code.match(start) || []).length;
    }
    if (count > 0) found.push([name, count]);
  }
  return found;
}

/** The crates below ROOTS in `meta`, over normal dependencies, without our own members: name -> dirs. */
function cratesOf(meta) {
  const packages = new Map(meta.packages.map((p) => [p.id, p]));
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const members = new Set(meta.workspace_members);
  const todo = meta.packages.filter((p) => members.has(p.id) && ROOTS.includes(p.name)).map((p) => p.id);
  if (todo.length !== ROOTS.length) throw new Error(`not every one of ${ROOTS.join(', ')} is a member`);
  const seen = new Set();
  while (todo.length) {
    const id = todo.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    for (const d of nodes.get(id).deps) if (d.dep_kinds.some((k) => k.kind === null)) todo.push(d.pkg);
  }
  return [...seen].filter((id) => !members.has(id)).map((id) => {
    const p = packages.get(id);
    return { name: p.name, version: p.version, dir: path.dirname(p.manifest_path) };
  });
}

/** What is wrong with `crates` under `rows`. Two versions of a crate each stand under its rows. */
function faultsOf(crates, rows) {
  const faults = [];
  const used = new Map(rows.map((r) => [r, 0]));
  for (const c of crates) {
    if (DECLARE.has(c.name)) continue;
    for (const [file, count] of startsOf(c.dir)) {
      const row = rows.find((r) => r[0] === c.name && r[1] === file);
      if (row) used.set(row, Math.max(used.get(row), count));
      if (!row || count > row[2]) {
        faults.push(`${c.name} ${c.version}: ${file} names ${count} start(s) of a program, ${row ? `its row says ${row[2]}` : 'and has no row'}`);
      }
    }
  }
  for (const [r, count] of used) {
    if (count < r[2]) faults.push(`${r[0]}: ${r[1]}: its row says ${r[2]} and the file names ${count}: take it out, or lower it`);
  }
  return faults;
}

function metadata() {
  const args = ['metadata', '--format-version', '1', '--locked', '--all-features', '--filter-platform', 'x86_64-pc-windows-msvc'];
  return JSON.parse(execFileSync('cargo', args, { cwd: path.resolve(__dirname, '..'), maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'inherit'] }));
}

function selftest() {
  const tree = fs.mkdtempSync(path.join(os.tmpdir(), 'console-child-crates-'));
  const crate = (name, files) => {
    for (const [f, text] of Object.entries(files)) {
      fs.mkdirSync(path.dirname(path.join(tree, name, f)), { recursive: true });
      fs.writeFileSync(path.join(tree, name, f), text);
    }
    return { name, version: '1.0.0', dir: path.join(tree, name) };
  };
  const one = 'fn f() { std::process::Command::new("x").spawn(); }\n';
  const cells = [
    ['a start with no row', { 'src/lib.rs': one }, [], 1],
    ['one with a row', { 'src/lib.rs': one }, [['a', 'src/lib.rs', 1, 'why']], 0],
    ['a second start beside the one of the row', { 'src/lib.rs': one + one }, [['a', 'src/lib.rs', 1, 'why']], 1],
    ['a stale row', { 'src/lib.rs': 'fn f() {}\n' }, [['a', 'src/lib.rs', 1, 'why']], 1],
    ["the system's own call", { 'src/lib.rs': 'unsafe { CreateProcessW(a) };\n' }, [], 1],
    ["the shell's", { 'src/lib.rs': 'unsafe { ShellExecuteExW(a) };\n' }, [], 1],
    ["C's", { 'src/a.c': 'int f(void) { return system("x"); }\n' }, [], 1],
    ["C's popen", { 'src/a.c': 'FILE *f = _popen("x", "r");\n' }, [], 1],
    ["Rust's name for C's", { 'src/lib.rs': 'unsafe { libc::system(a) };\n' }, [], 1],
    ['a comment', { 'src/lib.rs': '// Command::new("x")\nlet a = 1; // CreateProcessW(a)\n', 'src/a.h': ' * system (x)\nint a; /* the system (x) */\n' }, [], 0],
    ['a method named system', { 'src/lib.rs': 'let a = Zone::system(); b.system(); fn system() {}\n' }, [], 0],
    ['its tests, its examples and its build script', { 'tests/a.rs': one, 'examples/a.rs': one, 'build.rs': one, 'src/tests.rs': one }, [], 0],
  ];
  let wrong = 0;
  cells.forEach(([what, files, rows, want], i) => {
    fs.mkdirSync(path.join(tree, String(i)));
    const c = crate(`${i}/a`, files);
    const got = faultsOf([{ ...c, name: 'a' }], rows).length;
    if (got !== want) {
      wrong += 1;
      console.error(`selftest: ${what}: ${got} fault(s), not ${want}`);
    }
  });
  fs.rmSync(tree, { recursive: true, force: true });
  console.log(`console-child-crates selftest: ${wrong === 0 ? `all ${cells.length} cells as expected` : `${wrong} of ${cells.length} cells wrong`}`);
  return wrong === 0 ? 0 : 1;
}

function main() {
  if (process.argv.includes('--selftest')) return selftest();
  const crates = cratesOf(metadata());
  if (process.argv.includes('--list')) {
    for (const c of crates) for (const [f, n] of startsOf(c.dir)) if (!DECLARE.has(c.name)) console.log(`${c.name} ${c.version} ${f} ${n}`);
    return 0;
  }
  const faults = faultsOf(crates, ROWS);
  for (const f of faults) console.error(f);
  console.log(`console-child-crates: ${crates.length} crates read, ${ROWS.length} rows, ${faults.length} fault(s)`);
  if (faults.length) console.error("The service's worker has no console, so a console program that a crate starts opens a window on the person's screen unless the start says CREATE_NO_WINDOW. Read the start, then write its row.");
  return faults.length ? 1 : 0;
}

process.exitCode = main();
