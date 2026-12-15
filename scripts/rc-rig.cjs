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
//
// It stops on its own: at --until, after --max-sessions, after two failed sessions in a row (a device that refuses
// is not asked again and again), when DIR/STOP exists, or on SIGINT/SIGTERM. Each stop ends the running session with
// the viewer's own Disconnect or by closing its browser, so the device closes its peer.
//
// The moving hours are the daemon's, never the rig's own guess: after a day, `node scripts/rc-pair.cjs --hours FROM..TO
// --host HEX --api env --save F --rig DIR/sessions.ndjson` sums each session's moving windows from its heartbeats.

'use strict';

const fs = require('fs');
const path = require('path');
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
  if (o.overlapS * 2 > o.sessionMin * 60) throw new Error('--overlap-s is at most half a session');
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

function main() {
  const o = parseArgs(process.argv.slice(2));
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
  let stopping = false;
  // A stop never kills the viewer first: the spec watches the STOP file every 10 s and ends its session with the
  // page's own Disconnect, then closes the browser, so the device closes its peer. A runner killed outright can leave
  // its browser behind, and the session open on the device. Only a runner that has not ended a minute later is killed.
  const stop = (why) => {
    if (stopping) return;
    stopping = true;
    note(`stop: ${why}`);
  };
  // A signal during a session writes the STOP file, which the session's spec reads within 10 s; the file then stays,
  // so the rig does not start again until someone removes it. A stop between sessions has nothing to end.
  const onSignal = (sig) => {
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
  const sessionMs = o.sessionMin * 60_000;
  const overlapMs = o.overlapS * 1000;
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
      RC_CLASS_AGENT_ID: o.agent,
      RC_CLASS_SECONDS: String(o.sessionMin * 60),
      RC_CLASS_FPS: String(o.fps),
      RC_CLASS_OUT: out,
      RC_CLASS_LABEL: o.label,
      RC_CLASS_STOP: path.resolve(stopFile),
    };
    // Playwright's own CLI under this Node, with no shell between: the same on every OS.
    const ui = path.join(ROOT, 'ui');
    const cli = require.resolve('@playwright/test/cli', { paths: [ui] });
    const fd = fs.openSync(path.join(o.log, `session-${k}.log`), 'a');
    const child = spawn(process.execPath, [cli, 'test', '-c', 'playwright.browser-class.config.ts', `--project=${o.project}`], {
      cwd: ui,
      env,
      stdio: ['ignore', fd, fd],
    });
    children.add(child);
    // Overlapped: the next session starts before this one is due to end, on a clock of its own.
    let successor = overlapMs > 0 ? setTimeout(() => {
      successor = null;
      next();
    }, sessionMs - overlapMs) : null;
    child.on('exit', (code) => {
      children.delete(child);
      fs.closeSync(fd);
      failedInARow = code === 0 ? 0 : failedInARow + 1;
      note(`session ${k}: end, exit ${code}${children.size ? ` (${children.size} still live)` : ''}`);
      if (stopping) return;
      if (overlapMs > 0) {
        // Ended before its successor started (a failure, or a short session): start it now, or the device locks.
        if (successor) {
          clearTimeout(successor);
          successor = null;
          next();
        }
        return;
      }
      // The gap, watched: a STOP file ends it at once.
      const until = Date.now() + o.gapMin * 60_000;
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

if (require.main === module) {
  try {
    main();
  } catch (e) {
    console.error(`rc-rig: ${e.message}`);
    process.exit(2);
  }
}

module.exports = { leaseHolder, parseArgs };
