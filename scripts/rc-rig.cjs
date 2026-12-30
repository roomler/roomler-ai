#!/usr/bin/env node
//
// rc-rig.cjs — FR-167 lane L6 (#4989): the forced-load rig. Moving RC sessions on a schedule, one after another, so a
// phase's delete gate gets its traffic (FR-167 D21: 20 moving hours since the flip, of which forced sessions may
// supply any part) and its pairs get their rounds, without a person in the loop.
//
// RUN (from the repository's root, where the viewer runs: on the device itself for a self-session, docs/rc-field-rig.md)
//
//   set -a; . <key file>; set +a      # the viewer's sign-in, from the environment only (never argv)
//   node scripts/rc-rig.cjs --agent HEX --project msedge --log DIR [--session-min 50] [--gap-min 10]
//        [--until 2026-12-16T18:00Z] [--max-sessions N] [--fps 60] [--label TEXT]
//        [--lease FILE --who W-7] [--overlap-s 60 --gap-min 0]
//
//   --agent      the device, by its exact id
//   --project    a project of ui/playwright.browser-class.config.ts: msedge, chrome, moz-firefox or firefox
//   --log DIR    the rig's folder: rig.log (one line an event), sessions.ndjson (the spec's summary, a line a
//                session), and the STOP file it watches
//   --fps        the viewer's pinned pick (roomler-rc-fps), 60 by default: no stored pick can ask a host above it
//   --lease      a lease file (`<from> – <until> · <who> · <what>`, `released <UTC> · <who>`): a session starts only
//                while the newest live line is --who's and covers the session's planned end. neo16 runs only so.
//   --overlap-s  start each session this many seconds before the one running is due to end (with --gap-min 0), so
//                the device is never without a live session until the rig stops. For a device whose lock_on_end is
//                `auto`: it locks when its LAST live session ends, and a locked screen shows no motion. The two
//                sessions run side by side for about that long; `rc-pair.cjs --hours` counts their moving time once.
//                It needs the device's `rc_max_sessions` at 2 or more and no org sessions-at-once cap: two sessions are
//                live at every boundary. 30 s at least, and more than the successor's sign-in-to-live time plus one
//                15 s retry; a session at least `2 × overlap + 300 s` long, so never three run at once. Each session
//                started while another was live is marked `overlapped` in sessions.ndjson (a warm device), and
//                `rc-pair.cjs --connects` keeps those Connects out of the first-attempt rate.
//
//   node scripts/rc-rig.cjs --self-test     the argument checks, the lease, and a signal with a successor pending
//
// It stops on its own: at --until, after --max-sessions, after two failed sessions in a row (a device that refuses
// is not asked again and again), when DIR/STOP exists, or on SIGINT/SIGTERM. Each stop ends the running session with
// the viewer's own Disconnect or by closing its browser, so the device closes its peer, and a pending successor is
// dropped, so the rig exits within seconds of its last session's end. A second signal kills the runners at once.
//
// The moving hours are the daemon's, never the rig's own guess: after a day, `node scripts/rc-pair.cjs --hours FROM..TO
// --host HEX --api env --save F --rig DIR/sessions.ndjson` sums each session's moving windows from its heartbeats.

'use strict';

const fs = require('fs');
const path = require('path');
const os = require('os');
const { spawn } = require('child_process');

const ROOT = path.resolve(__dirname, '..');
const PROJECTS = ['msedge', 'chrome', 'moz-firefox', 'firefox'];
const HEX24 = /^[0-9a-f]{24}$/;

function parseArgs(argv) {
  const o = { sessionMin: 50, gapMin: 10, fps: '60', maxSessions: Infinity, label: 'rig', overlapS: 0 };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const v = () => argv[++i];
    if (a === '--agent') o.agent = v();
    else if (a === '--project') o.project = v();
    else if (a === '--log') o.log = v();
    else if (a === '--session-min') o.sessionMin = Number(v());
    else if (a === '--gap-min') o.gapMin = Number(v());
    else if (a === '--until') o.until = Date.parse(String(v()).replace(/T(\d\d:\d\d)Z$/, 'T$1:00Z'));
    else if (a === '--max-sessions') o.maxSessions = Number(v());
    else if (a === '--fps') o.fps = v();
    else if (a === '--label') o.label = v();
    else if (a === '--lease') o.lease = v();
    else if (a === '--who') o.who = v();
    else if (a === '--overlap-s') o.overlapS = Number(v());
    else if (a === '--dry-run') o.dryRun = true;
    else throw new Error(`unknown argument ${a}`);
  }
  if (!HEX24.test(o.agent || '')) throw new Error('--agent is the device id, 24 hex');
  if (!PROJECTS.includes(o.project)) throw new Error(`--project is one of ${PROJECTS.join(', ')}`);
  if (!o.log) throw new Error('--log DIR');
  if (!(o.sessionMin >= 1 && o.sessionMin <= 240)) throw new Error('--session-min is 1 to 240');
  if (!(o.gapMin >= 0 && o.gapMin <= 240)) throw new Error('--gap-min is 0 to 240');
  if (!['60', '120', '144'].includes(String(o.fps))) throw new Error('--fps is 60, 120 or 144');
  if (o.until !== undefined && !Number.isFinite(o.until)) throw new Error('--until is a UTC time with a date');
  if (o.lease && !o.who) throw new Error('--lease needs --who: whose line holds it');
  if (!(o.overlapS >= 0 && o.overlapS <= 600)) throw new Error('--overlap-s is 0 to 600');
  if (o.overlapS > 0 && o.gapMin !== 0) throw new Error('--overlap-s needs --gap-min 0: the sessions overlap, they leave no gap');
  if (o.overlapS > 0 && o.overlapS < 30) throw new Error('--overlap-s is 30 at least: the successor must be live before the last one ends');
  // A session's runner lives its length plus its start (sign-in, up to 30 + 90 s to connect) and its end (15 s): a
  // session shorter than two overlaps plus that would put three on the device at once, and the third meets agent_busy.
  if (o.overlapS > 0 && 2 * o.overlapS + 300 > o.sessionMin * 60) throw new Error('--overlap-s: a session must last at least 2 × overlap + 300 s');
  if (o.dryRun && o.maxSessions === Infinity) o.maxSessions = 3;
  return o;
}

/**
 * The lease's holder now: the newest claim, in file order, whose span covers now and that its holder has not released
 * on a later line. A claim that does not cover now changes nothing (a reservation for tonight, or a past one).
 */
function leaseHolder(text, now) {
  let held = null;
  for (const raw of text.split(/\r?\n/)) {
    const s = raw.trim();
    if (!s || s.startsWith('#')) continue;
    const rel = /^released\s+(\d{4}-\d\d-\d\dT\d\d:\d\dZ)\s+·\s+(\S+)/.exec(s);
    if (rel) {
      if (held && held.who === rel[2] && now >= Date.parse(rel[1].replace(/Z$/, ':00Z'))) held = null;
      continue;
    }
    const claim = /^(\d{4}-\d\d-\d\dT\d\d:\d\dZ)\s+[–-]\s+(\d{4}-\d\d-\d\dT\d\d:\d\dZ)\s+·\s+(\S+)/.exec(s);
    if (claim) {
      const from = Date.parse(claim[1].replace(/Z$/, ':00Z'));
      const until = Date.parse(claim[2].replace(/Z$/, ':00Z'));
      if (now >= from && now < until) held = { from, until, who: claim[3] };
    }
  }
  return held;
}

function iso(ms) {
  return new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z');
}

/**
 * The rig. `spawnRunner(env, fd, project)` starts one session's runner (Playwright's CLI by default; the self-test's
 * fake), and `msPerMin` is a minute of the schedule (the self-test's is shorter, so its cell runs in seconds).
 */
function main(argv = process.argv.slice(2), spawnRunner = playwrightRunner, msPerMin = 60_000) {
  const o = parseArgs(argv);
  fs.mkdirSync(o.log, { recursive: true });
  const logFile = path.join(o.log, 'rig.log');
  const stopFile = path.join(o.log, 'STOP');
  const out = path.join(path.resolve(o.log), 'sessions.ndjson');
  const note = (s) => {
    const line = `${iso(Date.now())} ${s}`;
    fs.appendFileSync(logFile, `${line}\n`);
    console.log(line);
  };
  if (!o.dryRun) {
    const missing = ['the server', 'the org', 'the sign-in'].filter(
      (_, k) =>
        ![process.env.E2E_BASE_URL || process.env.VMTEST_SERVER, process.env.E2E_VMTEST_TENANT_ID || process.env.VMTEST_TENANT_ID, (process.env.E2E_VMTEST_EMAIL || process.env.VMTEST_ADMIN_EMAIL) && (process.env.E2E_VMTEST_PASSWORD || process.env.VMTEST_ADMIN_PASSWORD)][k],
    );
    if (missing.length) throw new Error(`not in the environment: ${missing.join(', ')} (load the key file with set -a; . FILE; set +a)`);
  }
  const children = new Set();
  const successors = new Set();
  let stopping = false;
  // A stop never kills the viewer first: the spec watches the STOP file every 10 s and ends its session with the
  // page's own Disconnect, then closes the browser, so the device closes its peer. A runner killed outright can leave
  // its browser behind, and the session open on the device. Only a runner that has not ended a minute later is killed.
  const stop = (why) => {
    if (stopping) return;
    stopping = true;
    // A pending successor holds the process alive for up to a session: drop it, so the rig ends with its runners.
    for (const t of successors) clearTimeout(t);
    successors.clear();
    note(`stop: ${why}`);
  };
  // A signal during a session writes the STOP file, which the session's spec reads within 10 s; the file then stays,
  // so the rig does not start again until someone removes it. A stop between sessions has nothing to end.
  const onSignal = (sig) => {
    if (stopping && children.size > 0) {
      note(`${sig} again: the runners are killed now`);
      for (const c of children) c.kill();
      return;
    }
    if (children.size > 0 && !fs.existsSync(stopFile)) fs.writeFileSync(stopFile, `${iso(Date.now())} ${sig}\n`);
    stop(sig);
    for (const c of children) {
      setTimeout(() => {
        if (c.exitCode === null && c.signalCode === null) {
          note('the session had not ended a minute after the stop: its runner is killed');
          c.kill();
        }
      }, 60_000).unref();
    }
  };
  process.on('SIGINT', () => onSignal('SIGINT'));
  process.on('SIGTERM', () => onSignal('SIGTERM'));
  if (fs.existsSync(stopFile)) throw new Error(`${stopFile} exists: the rig was stopped; remove the file to start it again`);

  let n = 0;
  let failedInARow = 0;
  const sessionMs = o.sessionMin * msPerMin;
  const overlapMs = (o.overlapS * msPerMin) / 60;
  note(`start: device …${o.agent.slice(-6)}, ${o.project}, ${o.sessionMin} min sessions, ${overlapMs ? `each starting ${o.overlapS} s before the last ends` : `${o.gapMin} min gaps`}, fps ${o.fps}${o.until ? `, until ${iso(o.until)}` : ''}${o.lease ? `, lease ${path.basename(o.lease)} as ${o.who}` : ''}`);

  const next = () => {
    if (stopping) return;
    const now = Date.now();
    if (fs.existsSync(stopFile)) return stop('the STOP file');
    if (n >= o.maxSessions) return stop(`${n} sessions run`);
    if (o.until && now + sessionMs > o.until) return stop(`the next session would end after ${iso(o.until)}`);
    if (failedInARow >= 2) return stop('two failed sessions in a row');
    if (o.lease) {
      const h = leaseHolder(fs.readFileSync(o.lease, 'utf8'), now);
      if (!h || h.who !== o.who) return stop(`the lease is not ${o.who}'s now (${h ? `${h.who}'s until ${iso(h.until)}` : 'nobody holds it'})`);
      if (now + sessionMs + 120_000 > h.until) return stop(`the lease ends ${iso(h.until)}, before the next session would`);
    }
    n++;
    const k = n;
    note(`session ${k}: start${children.size ? ` (${children.size} still live)` : ''}`);
    if (o.dryRun) {
      note(`session ${k}: dry run, nothing started`);
      return setTimeout(next, 10);
    }
    const env = {
      ...process.env,
      RC_CLASS_LIVE: String(children.size),
      RC_CLASS_AGENT_ID: o.agent,
      RC_CLASS_SECONDS: String(o.sessionMin * 60),
      RC_CLASS_FPS: String(o.fps),
      RC_CLASS_OUT: out,
      RC_CLASS_LABEL: o.label,
      RC_CLASS_STOP: path.resolve(stopFile),
    };
    const fd = fs.openSync(path.join(o.log, `session-${k}.log`), 'a');
    const child = spawnRunner(env, fd, o.project);
    children.add(child);
    // Overlapped: the next session starts before this one is due to end, on a clock of its own. Unref'd: the live
    // runner keeps the process alive meanwhile, and a stop never waits for it.
    let successor = null;
    if (overlapMs > 0) {
      successor = setTimeout(() => {
        successors.delete(successor);
        successor = null;
        next();
      }, sessionMs - overlapMs);
      successor.unref();
      successors.add(successor);
    }
    child.on('exit', (code) => {
      children.delete(child);
      fs.closeSync(fd);
      failedInARow = code === 0 ? 0 : failedInARow + 1;
      note(`session ${k}: end, exit ${code}${children.size ? ` (${children.size} still live)` : ''}`);
      const pending = successor;
      if (pending) {
        clearTimeout(pending);
        successors.delete(pending);
        successor = null;
      }
      if (stopping) return;
      if (overlapMs > 0) {
        // Ended before its successor started (a failure, or a short session): start it now, or the device locks.
        if (pending) next();
        return;
      }
      // The gap, watched: a STOP file ends it at once.
      const until = Date.now() + o.gapMin * msPerMin;
      const tick = () => {
        if (stopping) return;
        if (fs.existsSync(stopFile)) return stop('the STOP file');
        if (Date.now() >= until) return next();
        setTimeout(tick, 10_000);
      };
      tick();
    });
  };
  next();
}

/** Playwright's own CLI under this Node, with no shell between: the same on every OS. */
function playwrightRunner(env, fd, project) {
  const ui = path.join(ROOT, 'ui');
  const cli = require.resolve('@playwright/test/cli', { paths: [ui] });
  return spawn(process.execPath, [cli, 'test', '-c', 'playwright.browser-class.config.ts', `--project=${project}`], {
    cwd: ui,
    env,
    stdio: ['ignore', fd, fd],
  });
}

/**
 * The self-test's runner: a Node child that stands for a session until the STOP file appears (as the spec does), and
 * records RC_CLASS_LIVE. It runs nothing else and reaches no network.
 */
function fakeRunner(env, fd) {
  const code = `const fs=require('fs');fs.appendFileSync(process.env.RC_CLASS_OUT,JSON.stringify({live:process.env.RC_CLASS_LIVE})+'\\n');setInterval(()=>{if(fs.existsSync(process.env.RC_CLASS_STOP))process.exit(0)},100)`;
  return spawn(process.execPath, ['-e', code], { env, stdio: ['ignore', fd, fd] });
}

const FAKE_ENV = { E2E_BASE_URL: 'http://127.0.0.1:9', E2E_VMTEST_TENANT_ID: 't', E2E_VMTEST_EMAIL: 'e', E2E_VMTEST_PASSWORD: 'p' };

/** A self-test minute: a 10 min session lasts 10 s, a 60 s overlap 1 s, and a successor is due 9 s after its session. */
const SELF_TEST_MS_PER_MIN = 1000;

/**
 * The self-test's rig process (`--self-test-rig DIR`): fake runners, a minute of the schedule a second, and a SIGINT
 * once the second session is live, so its successor is pending, due 9 s later, at the signal.
 */
function selfTestRig(dir) {
  Object.assign(process.env, FAKE_ENV);
  const argv = ['--agent', '0'.repeat(24), '--project', 'msedge', '--log', dir, '--session-min', '10', '--gap-min', '0', '--overlap-s', '60'];
  main(argv, fakeRunner, SELF_TEST_MS_PER_MIN);
  const out = path.join(dir, 'sessions.ndjson');
  const t0 = Date.now();
  const poll = setInterval(() => {
    const lines = fs.existsSync(out) ? fs.readFileSync(out, 'utf8').trim().split('\n').filter(Boolean) : [];
    if (lines.length >= 2 || Date.now() - t0 > 20_000) {
      clearInterval(poll);
      process.emit('SIGINT', 'SIGINT');
    }
  }, 50);
}

function selfTest() {
  let bad = 0;
  const ok = (name, cond) => {
    console.log(`${cond ? 'ok  ' : 'FAIL'} ${name}`);
    if (!cond) bad++;
  };
  const base = ['--agent', 'a'.repeat(24), '--project', 'msedge', '--log', 'x'];
  const throws = (args) => {
    try {
      parseArgs([...base, ...args]);
      return false;
    } catch {
      return true;
    }
  };
  ok('defaults: 50 min sessions, 10 min gaps, no overlap', (() => {
    const o = parseArgs(base);
    return o.sessionMin === 50 && o.gapMin === 10 && o.overlapS === 0;
  })());
  ok('overlap needs --gap-min 0', throws(['--overlap-s', '60']));
  ok('overlap 60 s on 50 min sessions is accepted', !throws(['--overlap-s', '60', '--gap-min', '0']));
  ok('overlap below 30 s is refused', throws(['--overlap-s', '10', '--gap-min', '0']));
  ok('three at once refused (2 min sessions, 60 s overlap)', throws(['--session-min', '2', '--overlap-s', '60', '--gap-min', '0']));
  ok('7 min sessions, 60 s overlap accepted (420 >= 420)', !throws(['--session-min', '7', '--overlap-s', '60', '--gap-min', '0']));
  ok('an unknown argument is refused', throws(['--nope']));
  ok('--fps 90 is refused', throws(['--fps', '90']));
  const T = (s) => Date.parse(s);
  const lease = '2026-12-15T10:00Z – 2026-12-15T12:00Z · W-7 · rig\n2026-12-15T13:00Z – 2026-12-15T14:00Z · W-9 · x\nreleased 2026-12-15T11:00Z · W-7\n';
  ok('lease: held inside the span', leaseHolder(lease, T('2026-12-15T10:30:00Z'))?.who === 'W-7');
  ok('lease: released by its holder', leaseHolder(lease, T('2026-12-15T11:30:00Z')) === null);
  ok('lease: a later claim for another', leaseHolder(lease, T('2026-12-15T13:30:00Z'))?.who === 'W-9');
  ok('lease: nobody outside every span', leaseHolder(lease, T('2026-12-15T15:00:00Z')) === null);

  // The signal with a successor pending: a rig process of fake runners, SIGINT about 9 s in, while the second session
  // is live and its successor is due 9 s later. The rig must write STOP, see both runners end and exit well before
  // that successor would have fired (at about 18 s): a successor that held the process alive fails the cell.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'rc-rig-selftest-'));
  const t0 = Date.now();
  const r = require('child_process').spawnSync(process.execPath, [__filename, '--self-test-rig', dir], {
    timeout: 60_000,
    encoding: 'utf8',
    env: { ...process.env, ...FAKE_ENV },
  });
  const took = Date.now() - t0;
  const rig = fs.existsSync(path.join(dir, 'rig.log')) ? fs.readFileSync(path.join(dir, 'rig.log'), 'utf8') : '';
  const lives = fs.existsSync(path.join(dir, 'sessions.ndjson'))
    ? fs.readFileSync(path.join(dir, 'sessions.ndjson'), 'utf8').trim().split('\n').filter(Boolean).map((l) => JSON.parse(l).live)
    : [];
  ok(`a signal with a successor pending: the rig exits in seconds (${took} ms, status ${r.status}, signal ${r.signal})`, r.status === 0 && took < 14_000);
  ok('the signal wrote the STOP file', fs.existsSync(path.join(dir, 'STOP')));
  ok('the stop is logged, and both sessions ended', /stop: SIGINT/.test(rig) && /session 1: end/.test(rig) && /session 2: end/.test(rig));
  ok('no third session started after the stop', !/session 3: start/.test(rig));
  ok(`RC_CLASS_LIVE: 0 for the first session, 1 for the overlapped one (${JSON.stringify(lives)})`, lives[0] === '0' && lives[1] === '1');
  fs.rmSync(dir, { recursive: true, force: true });
  console.log(bad ? `self-test: ${bad} FAILED` : 'self-test: all ok');
  return bad ? 1 : 0;
}

if (require.main === module) {
  try {
    if (process.argv[2] === '--self-test') process.exit(selfTest());
    else if (process.argv[2] === '--self-test-rig') selfTestRig(process.argv[3]);
    else main();
  } catch (e) {
    console.error(`rc-rig: ${e.message}`);
    process.exit(2);
  }
}

module.exports = { leaseHolder, parseArgs };
