#!/usr/bin/env node
//
// rc-pair.cjs — FR-167 lane L6 (#4989): a phase's before and after, by FR-135 §14's method, from one command.
//
// WHY THIS EXISTS
//
//   Every FR-167 phase closes on a pair (FR-135 §14, FR-167 §9): its path read off and on, on one host, build, load
//   and instrument, in one window, alternating, at least two rounds of each. Each pair so far was read by hand, a
//   script per read, and the method lived in the reader's head. This reads a phase's own instrument lines, decides
//   each session's arm from what the daemon itself logged, applies §14's statistic, change and attribution rules, and
//   says whether what it read IS a pair, and if not, why. It measures. It decides nothing.
//
// RUN
//
//   node scripts/rc-pair.cjs <phase> <switch> <window> --host HEX [source] [--load TEXT] [--json] [--save FILE]
//   node scripts/rc-pair.cjs --phases          # the registry: each phase's switch, arm, metrics, what it cannot read
//   node scripts/rc-pair.cjs --self-test       # fixtures, the method's rules, and the Rust source it reads
//
//   <phase>   a registry key: R4a, R4b, R17-2, R17-3, R5, R7, R8, R12
//   <switch>  the path's wire name, which must be the phase's (a typo never reads another path's arm)
//   <window>  FROM..TO in UTC, e.g. 2026-12-15T21:00Z..2026-12-15T22:10Z: the rounds' one window
//
//   source, one of:
//   --api ORIGIN [--tenant HEX]   the server's own read path: GET /api/tenant/<tid>/agent/<aid>/logs?limit=500
//                                 (MANAGE_AGENTS; the newest 500 batches, however far back they reach: the harness
//                                 says so when they do not reach the window's start). The bearer
//                                 comes from RC_PAIR_TOKEN, or a sign-in with RC_PAIR_EMAIL and RC_PAIR_PASSWORD (or
//                                 VMTEST_ADMIN_EMAIL and VMTEST_ADMIN_PASSWORD): from the environment, never argv,
//                                 never printed. The org: --tenant, RC_PAIR_TENANT or VMTEST_TENANT_ID.
//   --rows FILE...                lines saved before: NDJSON of lines, or the API's own JSON answer ({"batches": …}).
//
//   --save FILE   with --api: add the lines the API answered to FILE (NDJSON, one copy of each line) and read the
//                 pair from all of them. The API answers its newest 500 batches only, about 40 minutes of a session's
//                 uploads, so a longer window is read by running the same command after each round. --rows FILE
//                 re-reads it offline.
//   --load TEXT   the load the rounds ran (§14: one load), printed with the result; the harness cannot see it.
//
// THE METHOD (FR-135 §14, "How a pair is read"), and what this checks of it
//
//   one host       one agent id; rows of another agent are dropped and counted
//   one build      every line's agent version (the batch's `agent_version`) is one; two builds is no pair
//   one window     the window given; nothing outside it is read
//   the arms       the path off ("before") and on ("after"), each session's arm from the daemon's own log: a field the
//                  heartbeat carries (`capture_wait`, `capture_stage`; R8's `encode_stage`, which the old loop's heartbeat
//                  lacks, so a heartbeat without it is off: a session refused at its start reads off), or the per-session line
//                  "FR-135 media paths: rc_media_legacy and rc_media_canary decided this session" (a canary entry not
//                  refused = on; a legacy entry, listed or implied = off; a session neither key decided this path for
//                  = its build's default: off, or on from the release that flipped it, `arm.defaultOnFrom`)
//   the rounds     a round is a run of consecutive sessions on one arm (a drop and a reconnect inside a round make two
//                  sessions, still one round); at least two rounds of each arm, which alternate by construction (off
//                  on off on, or on off on off). A session that logged no arm takes no part, with a note.
//   the effect     R17's switch on is not its path taken: where the path logs its own line (with no session id), the
//                  lines in the window are counted by form and printed beside the pair
//   the statistic  each metric's own: p50 and p90 (or p5) for a time, the mean for a rate, freezes per 10 min of moving
//                  windows direct and per 5 min relayed; every reading listed when an arm has fewer than ten
//   the change     after minus before, and that divided by before in %; no ratio when before is 0; each metric says
//                  which direction is better
//   the spread     each round's own statistic; a change smaller than the larger arm's round-to-round range is
//                  "inside spread", which is no gain (R3's rule, FR-135 §14)
//
//   A moving window is one whose real frame rate, (frames encoded − keepalive frames) / window, is 5 or more
//   (FR-135 §13's R0 week read, 2026-11-14). The counters `frames_*` and `viewer_freezes` are cumulative within a
//   session, so a window is the difference between two consecutive heartbeats of one session; a session's first
//   heartbeat has no window.
//
// The core runs under Node with no dependency. It is `.cjs` because the repo's root package.json declares no type.

'use strict';

const fs = require('fs');
const path = require('path');

// ---------------------------------------------------------------- the registry

/** The instrument lines, by the start of their message. */
const HB_FFMPEG = 'FFmpeg DC pump heartbeat';
const HB_VP9 = 'VP9-444 DC pump heartbeat';
const PATHS_LINE = 'FR-135 media paths: rc_media_legacy and rc_media_canary decided this session';
const CARRIER_LINE = 'session carrier recorded';

/**
 * Each metric: what it reads from a window, its statistic, and which way is better.
 * `kind`: `time` (p50 and p90 of moving windows), `time_p5` (p50 and p5: a delivered rate, where the low tail
 * matters), `rate` (the mean), `freezes` (per 10 min direct, per 5 min relayed, of moving windows).
 */
const METRICS = {
  fps_moving: {
    label: 'real fps, moving windows',
    kind: 'time_p5',
    better: 'higher',
    unit: 'fps',
    read: (w) => (w.moving ? w.realFps : null),
  },
  encode_ms: {
    label: 'encode ms a frame (avg_encode_ms), moving windows',
    kind: 'time',
    better: 'lower',
    unit: 'ms',
    read: (w) => (w.moving ? num(w.f.avg_encode_ms) : null),
  },
  capture_ms: {
    label: 'capture ms a frame (avg_capture_ms), moving windows',
    kind: 'time',
    better: 'lower',
    unit: 'ms',
    read: (w) => (w.moving ? num(w.f.avg_capture_ms) : null),
  },
  readback_ms: {
    label: 'readback ms a frame (avg_readback_ms), moving windows',
    kind: 'time',
    better: 'lower',
    unit: 'ms',
    read: (w) => (w.moving ? num(w.f.avg_readback_ms) : null),
  },
  send_wait_ms: {
    label: 'send wait ms (send_wait_avg_ms), moving windows',
    kind: 'time',
    better: 'lower',
    unit: 'ms',
    read: (w) => (w.moving ? num(w.f.send_wait_avg_ms) : null),
  },
  viewer_age_ms: {
    label: "the viewer's frame age (viewer_age_ms), moving windows",
    kind: 'time',
    better: 'lower',
    unit: 'ms',
    read: (w) => (w.moving ? num(w.f.viewer_age_ms) : null),
  },
  asks_per_30s: {
    label: 'capture asks per 30 s (frames_captured + frames_empty)',
    kind: 'rate',
    better: 'lower',
    unit: '/30 s',
    read: (w) => (w.asks === null ? null : (w.asks / w.seconds) * 30),
  },
  freezes: {
    label: 'freezes (viewer_freezes) in moving windows',
    kind: 'freezes',
    better: 'lower',
    unit: 'per 10 min direct, per 5 min relayed',
    read: (w) => (w.moving ? w.freezes : null),
  },
};

/**
 * The phases. `arm.field`: the heartbeat's own boolean says the arm, and `arm.absent` the arm of a heartbeat without it
 * (R8: the old loop logs no `encode_stage`). `arm.paths`: the per-session paths line does, and `arm.defaultOnFrom` the
 * release whose build runs the path with no key asking (FR-167 D38: `dc_sink`). ⚠️ A CI build of the flip's own PR
 * reports the newest release's version, so its sessions read as that release's default: read such a session's own line
 * (`FR-135 R7 — dc_sink`), not this.
 * `external`: what the phase's pair also needs that no log line carries; printed with every result, so a pair is
 * never read as complete without it.
 */
const PHASES = {
  R4a: {
    title: 'R4a, the capture wait (#3275)',
    switch: 'capture_wait',
    arm: { field: 'capture_wait' },
    lines: [HB_FFMPEG, HB_VP9],
    metrics: ['asks_per_30s', 'encode_ms', 'fps_moving', 'freezes'],
    external: ["L4 p50 / p95 by probe-target on FR-98 cells 3 and 4 (#3275's own A/B)"],
  },
  R4b: {
    title: 'R4b, the capture stage (#4782)',
    switch: 'capture_stage',
    arm: { field: 'capture_stage' },
    lines: [HB_FFMPEG],
    metrics: ['fps_moving', 'capture_ms', 'encode_ms', 'freezes'],
    external: ['L4 on FR-98 cells 3 and 4', "N10 and L4 on hevc_qsv 1080p at 60"],
  },
  'R17-2': {
    title: "R17 PR 2, the COPY-queue readback (#4836)",
    switch: 'copy_readback',
    arm: { paths: true },
    lines: [HB_FFMPEG],
    metrics: ['readback_ms', 'fps_moving', 'encode_ms'],
    external: ["the Radeon's 3D engine by process, read on the host"],
    // The switch on is not the path taken: the readback moves only where the proof passed. These lines name no session.
    effects: [{ msg: 'DXGI-direct: copy_readback is on for this session (FR-135 R17)', key: 'form' }],
  },
  'R17-3': {
    title: 'R17 PR 3, the route across adapters (#4851)',
    switch: 'cross_adapter',
    arm: { paths: true },
    lines: [HB_FFMPEG],
    metrics: ['fps_moving', 'encode_ms', 'freezes'],
    external: ["roomlerd's share of the Radeon's 3D engine per process", "the 5090's P-state and link"],
    effects: [
      { msg: 'FR-135 R17: cross_adapter is on for this session', key: 'class' },
      { msg: 'DXGI-direct: cross_adapter claims this session (FR-135 R17)', key: 'form' },
    ],
  },
  R5: {
    title: 'R5, the gpu-shared child (not built)',
    switch: 'zero_copy_shared',
    arm: { paths: true },
    lines: [HB_FFMPEG],
    metrics: ['asks_per_30s', 'encode_ms', 'fps_moving'],
    external: ['a reopen across a lock edge (FR-135 §7.5)'],
  },
  R7: {
    title: 'R7, DcSink, the DC mutex out (#4994)',
    switch: 'dc_sink',
    // FR-167 D38: new by default, so an OFF round is `rc_media_legacy=dc_sink` and an ON round needs no key.
    arm: { paths: true, defaultOnFrom: '0.4.253' },
    lines: [HB_FFMPEG, HB_VP9],
    metrics: ['fps_moving', 'send_wait_ms', 'viewer_age_ms', 'freezes'],
    // FR-167 D27 (§5.1) is R7's pair, fixed before any GREEN. R7 moves the frame's stamp on purpose, so these two
    // read a different span on each arm, and a plain before/after of them is no change (FR-135 §14: a metric whose
    // meaning changed between its two reads is no pair).
    meaningChanged: {
      send_wait_ms: 'on dc_sink it holds the queue wait; the old arm leaves out its wait at the mutex (D27)',
      viewer_age_ms: "on dc_sink it holds the queue wait; D27 reads the old arm's age plus its mean wait at the mutex",
    },
    pairBy:
      "FR-167 D27 (§5.1): R7's two claims (the share of the sender-side wait outside send_wait, from dc_lock_ms's buckets and the STALL lines; a window's time at the mutex) and four reads of what the user sees (the viewer age corrected by the old arm's mutex wait, delivered fps as a mean, stall episodes, frames_dropped_backpressure)",
    external: ["D27's two claims and its corrected reads, which this harness does not compute", "the week's compare of freezes, IDRs and L4 by switch (FR-135 §14's R7 row)"],
  },
  R8: {
    title: 'R8, EncodeStage, one loop (part 1 built off: the FFmpeg loop)',
    switch: 'encode_stage',
    // #5003 review M1: the heartbeat says which loop ran. The paths line says what the keys asked, and a session
    // refused at its start (no capture stage, `bg_rebuild=0`, no sink) runs the old loop under a canary entry.
    arm: { field: 'encode_stage', absent: 'off' },
    lines: [HB_FFMPEG, HB_VP9],
    metrics: ['encode_ms', 'fps_moving', 'freezes'],
    external: ["VP9's rebuild stall at a dims change on a VP9-only Linux host", "N16's summary on an FFmpeg pair"],
  },
  R12: {
    title: 'R12, high refresh (not built)',
    switch: 'high_refresh',
    arm: { paths: true },
    lines: [HB_FFMPEG],
    metrics: ['fps_moving', 'encode_ms'],
    external: ['L4 at 120 and 144 on neo16 and the MacBook', "§3.5's delivered rate against the granted"],
  },
  D34: {
    title: 'FR-167 D34, one clock wherever a stage paces the capture (built off: one_clock)',
    switch: 'one_clock',
    // #5035: on where the paths line names `one_clock` as a canary entry that took, or as brought by a
    // `high_refresh` entry (`brought`); the pair reads it at 30 and 60 on the FFmpeg pump's staged sessions.
    arm: { paths: true },
    lines: [HB_FFMPEG],
    metrics: ['fps_moving', 'encode_ms', 'freezes'],
    external: ["the capture's delivered rate at 30 and 60 on each FFmpeg arm (WGC, scrap on DXGI, SYSTEM GDI)", "the stage's fine wait's cost on the GDI and WGC arms"],
  },
};

// ---------------------------------------------------------------- values

/** A field as the uploader stores it: a number, a boolean, a string, or a `?Debug` string ("Some(6)", "None"). */
function value(v) {
  if (v === null || v === undefined) return null;
  if (typeof v === 'number' || typeof v === 'boolean') return v;
  if (typeof v === 'object') {
    if (typeof v.$oid === 'string') return v.$oid;
    if (typeof v.$numberLong === 'string') return Number(v.$numberLong);
    if (typeof v.$numberInt === 'string') return Number(v.$numberInt);
    if (typeof v.$numberDouble === 'string') return Number(v.$numberDouble);
    return null;
  }
  let s = String(v).trim();
  if (s === 'None' || s === '') return null;
  const some = /^Some\((.*)\)$/.exec(s);
  if (some) s = some[1].trim();
  if (s.length >= 2 && s[0] === '"' && s[s.length - 1] === '"') return s.slice(1, -1);
  if (s === 'true') return true;
  if (s === 'false') return false;
  if (/^-?\d+(\.\d+)?([eE][-+]?\d+)?$/.test(s)) return Number(s);
  return s;
}

function num(v) {
  const x = value(v);
  return typeof x === 'number' && Number.isFinite(x) ? x : null;
}

function bool(v) {
  const x = value(v);
  return typeof x === 'boolean' ? x : null;
}

/** The path names in a `?Debug` list: `["capture_wait", "capture_stage"]`, or `["x:requires:y"]` for refusals. */
function names(v) {
  if (Array.isArray(v)) return v.map(String);
  const s = typeof v === 'string' ? v : '';
  const out = [];
  for (const m of s.matchAll(/"([^"]*)"/g)) out.push(m[1]);
  return out;
}

/** A line's time, in ms: an RFC 3339 string (the API), `{$date: …}` (a raw row), or a number. */
function tsMs(ts) {
  if (ts === null || ts === undefined) return NaN;
  if (typeof ts === 'number') return ts;
  if (typeof ts === 'string') return Date.parse(ts);
  if (typeof ts === 'object' && ts.$date !== undefined) {
    const d = ts.$date;
    if (typeof d === 'string') return Date.parse(d);
    if (typeof d === 'number') return d;
    if (d && typeof d.$numberLong === 'string') return Number(d.$numberLong);
  }
  return NaN;
}

function iso(ms) {
  return Number.isFinite(ms) ? new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z') : '?';
}

function last6(id) {
  return id ? String(id).slice(-6) : '?';
}

// ---------------------------------------------------------------- statistics

/** Nearest-rank percentile (FR-135 §14's R1 row reads its p90 by nearest rank). */
function pct(sorted, p) {
  if (sorted.length === 0) return null;
  const rank = Math.max(1, Math.ceil((p / 100) * sorted.length));
  return sorted[Math.min(sorted.length, rank) - 1];
}

function mean(xs) {
  return xs.length === 0 ? null : xs.reduce((a, b) => a + b, 0) / xs.length;
}

function round(x, d = 2) {
  if (x === null || x === undefined || !Number.isFinite(x)) return null;
  const k = 10 ** d;
  return Math.round(x * k) / k;
}

// ---------------------------------------------------------------- reading

/**
 * Normalise any accepted input into lines: `{ ts, msg, f, agent, version, session }`.
 * Accepts the API's answer (`{batches: [{agentId, agentVersion, sessionId, lines: [...]}]}`), a raw batch row
 * (`{agent_id, agent_version, lines}`), or a line (`{ts, msg, fields, agent_id?, agent_version?}`).
 */
function linesOf(doc, out) {
  if (!doc || typeof doc !== 'object') return out;
  if (Array.isArray(doc.batches)) {
    for (const b of doc.batches) linesOf(b, out);
    return out;
  }
  if (Array.isArray(doc.lines)) {
    const agent = doc.agentId ?? doc.agent_id ?? null;
    const version = doc.agentVersion ?? doc.agent_version ?? null;
    const session = doc.sessionId ?? doc.session_id ?? null;
    for (const l of doc.lines) out.push(lineOf(l, agent, version, session));
    return out;
  }
  if (typeof doc.msg === 'string') out.push(lineOf(doc, doc.agent_id ?? doc.agentId ?? null, doc.agent_version ?? doc.agentVersion ?? null, doc.session_id ?? null));
  return out;
}

/** A raw row's ids are bson (`{"$oid": …}`), the API's are hex strings: either reads as its hex, anything else as none. */
function idOf(v) {
  const x = value(v);
  return typeof x === 'string' && x !== '' ? x : null;
}

function lineOf(l, agent, version, session) {
  const f = l.fields && typeof l.fields === 'object' ? l.fields : {};
  // The line's own `session_id` first: a batch's is the session it was uploaded in, and one batch can hold two.
  const sid = idOf(f.session_id) ?? idOf(session);
  return {
    ts: tsMs(l.ts),
    msg: String(l.msg || ''),
    f,
    agent: idOf(agent),
    version: typeof version === 'string' && version !== '' ? version : null,
    session: sid,
  };
}

/** A line as --save writes it: the form --rows reads back. */
function rowOf(l) {
  // The time to the millisecond (`iso` drops it): a saved line must read back as the same line, or a merge keeps two.
  return { ts: new Date(l.ts).toISOString(), msg: l.msg, fields: l.f, agent_id: l.agent, agent_version: l.version, session_id: l.session };
}

/** Lines read before and lines read now, one copy of each (a line is its time, message, session and agent), in time order. */
function mergeLines(saved, fresh) {
  const key = (l) => `${l.ts}|${l.agent}|${l.session}|${l.msg}`;
  const seen = new Set();
  const out = [];
  for (const l of saved.concat(fresh)) {
    const k = key(l);
    if (seen.has(k)) continue;
    seen.add(k);
    out.push(l);
  }
  return out.sort((a, b) => a.ts - b.ts);
}

function readRowsFile(file) {
  const text = fs.readFileSync(file, 'utf8');
  const out = [];
  const trimmed = text.trim();
  if (trimmed.startsWith('{') && !trimmed.includes('\n{')) {
    // one JSON document (the API's answer)
    linesOf(JSON.parse(trimmed), out);
    return out;
  }
  for (const raw of text.split(/\r?\n/)) {
    const s = raw.trim();
    if (!s) continue;
    try {
      linesOf(JSON.parse(s), out);
    } catch {
      /* a line that is not JSON is not a row */
    }
  }
  return out;
}

/** The window argument: FROM..TO, each an ISO time; a bare `HH:MMZ` is not accepted (a date is part of a window). */
function parseWindow(s) {
  const m = /^(.+?)\.\.(.+)$/.exec(String(s || ''));
  if (!m) return null;
  const norm = (t) => (/T\d\d:\d\dZ$/.test(t) ? t.replace(/Z$/, ':00Z') : t);
  const from = Date.parse(norm(m[1]));
  const to = Date.parse(norm(m[2]));
  if (!Number.isFinite(from) || !Number.isFinite(to) || to <= from) return null;
  return { from, to };
}

// ---------------------------------------------------------------- the fold

/** Whether release `a` is `b` or later, by its numbers; null when either is no release's version. */
function atLeast(a, b) {
  const nums = (v) => (/^\d+(\.\d+)+/.exec(String(v ?? '')) || [''])[0].split('.').map(Number);
  const [x, y] = [nums(a), nums(b)];
  if (x.length < 2 || y.length < 2) return null;
  for (let i = 0; i < Math.max(x.length, y.length); i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) > (y[i] || 0);
  return true;
}

/** The arm of a session neither key decided the path for: its build's default. Null when a flipped path's build is unknown. */
function defaultArm(spec, version) {
  if (!spec.arm.defaultOnFrom) return 'off';
  const on = atLeast(version, spec.arm.defaultOnFrom);
  return on === null ? null : on ? 'on' : 'off';
}

/**
 * Fold the lines into sessions: each session's arm, carrier, build and windows.
 * Returns { sessions: Map, dropped: {otherAgent, outside}, versions: Set }.
 */
function fold(lines, phase, host, win) {
  const spec = typeof phase === 'string' ? PHASES[phase] : phase;
  const dropped = { otherAgent: 0, outside: 0 };
  const sessions = new Map();
  const versions = new Set();
  const effects = new Map(); // "msg · key=value" → count, for the lines that name the path taken and no session
  const get = (sid) => {
    if (!sessions.has(sid))
      sessions.set(sid, { id: sid, start: Infinity, end: -Infinity, arm: null, armFrom: null, armConflict: false, carrier: null, hb: [], windows: [] });
    return sessions.get(sid);
  };
  const sorted = lines.filter((l) => Number.isFinite(l.ts)).sort((a, b) => a.ts - b.ts);
  for (const l of sorted) {
    if (host && l.agent && l.agent !== host) {
      dropped.otherAgent++;
      continue;
    }
    if (l.ts < win.from || l.ts > win.to) {
      dropped.outside++;
      continue;
    }
    for (const e of spec.effects || [])
      if (l.msg.startsWith(e.msg)) {
        const k = `${e.msg} · ${e.key}=${value(l.f[e.key]) ?? '?'}`;
        effects.set(k, (effects.get(k) || 0) + 1);
      }
    if (!l.session) continue;
    const isHb = spec.lines.some((p) => l.msg.startsWith(p));
    if (l.msg.startsWith(PATHS_LINE)) {
      const s = get(l.session);
      if (spec.arm && spec.arm.paths) {
        // FR-167 D34: a path an entry brought (`one_clock`, by `high_refresh`) ran its new code as a canary's does.
        const canary = names(l.f.canary).concat(names(l.f.brought));
        const legacy = names(l.f.legacy).concat(names(l.f.implied));
        const why = (names(l.f.refused).find((r) => r.split(':')[0] === spec.switch) || '').split(':')[1];
        if (legacy.includes(spec.switch)) setArm(s, 'off', 'paths line');
        else if (canary.includes(spec.switch) && !why) setArm(s, 'on', 'paths line');
        // The crash guard takes the entry away, not the release's default (FR-167 D23), and a line that does not name
        // the path leaves it to the default too. Any other refusal is a path on its old code.
        else if (why && !['crashed', 'unguarded'].includes(why)) setArm(s, 'off', 'paths line');
      }
      continue;
    }
    if (l.msg.startsWith(CARRIER_LINE)) {
      const c = value(l.f.carrier);
      if (typeof c === 'string') get(l.session).carrier = c;
      continue;
    }
    if (!isHb) continue;
    const s = get(l.session);
    s.start = Math.min(s.start, l.ts);
    s.end = Math.max(s.end, l.ts);
    s.pump = l.msg.startsWith(HB_VP9) ? 'vp9' : 'ffmpeg';
    if (l.version) {
      versions.add(l.version);
      s.version = l.version;
    }
    if (spec.arm && spec.arm.field) {
      const b = bool(l.f[spec.arm.field]);
      if (b !== null) setArm(s, b ? 'on' : 'off', `heartbeat ${spec.arm.field}`);
      else if (spec.arm.absent) setArm(s, spec.arm.absent, `heartbeat without ${spec.arm.field}`);
    }
    s.hb.push(l);
  }
  for (const s of sessions.values()) {
    // Neither key decided the path: the build's default, off for every path this registry reads but a flipped one.
    if (s.arm === null && spec.arm && spec.arm.paths && s.hb.length > 0) {
      const arm = defaultArm(spec, s.version);
      if (arm) setArm(s, arm, `the build's default (${arm})`);
    }
    for (let i = 1; i < s.hb.length; i++) s.windows.push(windowOf(s.hb[i - 1], s.hb[i]));
  }
  for (const [id, s] of sessions) if (s.hb.length === 0) sessions.delete(id);
  return { sessions, dropped, versions, effects };
}

/**
 * The rounds: each a RUN of consecutive sessions on one arm, in time order. A drop and a reconnect inside a round make
 * two sessions of one arm, and they are still one round; read as two rounds, a lost connection would count as a round
 * of its own and pass "two of each" that the field never ran. Runs alternate by construction, so two runs of each arm
 * is §14's "off on off on, alternating, at least two rounds of each". A session with no arm takes no part.
 */
function runsOf(sessions) {
  const runs = [];
  for (const s of sessions) {
    if (s.arm === null) continue;
    const last = runs[runs.length - 1];
    if (last && last.arm === s.arm) last.sessions.push(s);
    else runs.push({ arm: s.arm, sessions: [s] });
  }
  return runs;
}

function setArm(s, arm, from) {
  if (s.arm !== null && s.arm !== arm) s.armConflict = true;
  if (s.arm === null) {
    s.arm = arm;
    s.armFrom = from;
  }
}

/** One window: the later heartbeat's own fields, and the differences of the cumulative counters. */
function windowOf(prev, cur) {
  const f = cur.f;
  const wms = num(f.window_ms);
  const seconds = wms && wms > 0 ? wms / 1000 : Math.max(0.001, (cur.ts - prev.ts) / 1000);
  const d = (k) => {
    const a = num(prev.f[k]);
    const b = num(f[k]);
    return a === null || b === null || b < a ? null : b - a;
  };
  const enc = d('frames_encoded');
  const keep = num(f.frames_keepalive) ?? 0;
  const realFps = enc === null ? null : Math.max(0, enc - keep) / seconds;
  const cap = d('frames_captured');
  const empty = d('frames_empty');
  return {
    ts: cur.ts,
    f,
    seconds,
    realFps,
    moving: realFps !== null && realFps >= 5,
    asks: cap === null ? null : cap + (empty ?? 0),
    freezes: d('viewer_freezes'),
  };
}

/**
 * The carrier line's words (`SessionCarrier::as_str`, session_carrier.rs), by §14's freeze unit. Exact words, never a
 * pattern: `overlay_direct` holds "direct" and `overlay_turn` holds "turn", and a pattern read one of them wrong. The
 * self-test fails on a word the daemon logs that is in neither set.
 */
const CARRIER_DIRECT = ['direct', 'overlay_direct'];
const CARRIER_RELAYED = ['turn', 'turn_local', 'overlay_turn', 'derp', 'org_relay'];

function carrierClass(c) {
  if (CARRIER_DIRECT.includes(c)) return 'direct';
  if (CARRIER_RELAYED.includes(c)) return 'relayed';
  return 'unknown';
}

// ---------------------------------------------------------------- the pair

function statOf(kind, readings, sessions) {
  const xs = readings.filter((x) => x !== null && Number.isFinite(x)).sort((a, b) => a - b);
  if (kind === 'freezes') {
    // per session's carrier: sum freezes and moving seconds by class, then the unit's rate
    const by = { direct: { n: 0, s: 0 }, relayed: { n: 0, s: 0 }, unknown: { n: 0, s: 0 } };
    for (const s of sessions) {
      const k = carrierClass(s.carrier);
      for (const w of s.windows)
        if (w.moving && w.freezes !== null) {
          by[k].n += w.freezes;
          by[k].s += w.seconds;
        }
    }
    const rate = (b, per) => (b.s > 0 ? (b.n / b.s) * per : null);
    return {
      n: xs.length,
      direct_per_10min: round(rate(by.direct, 600)),
      relayed_per_5min: round(rate(by.relayed, 300)),
      unknown_per_10min: round(rate(by.unknown, 600)),
      moving_s: round(by.direct.s + by.relayed.s + by.unknown.s, 0),
      head: by.direct.s > 0 ? rate(by.direct, 600) : by.relayed.s > 0 ? rate(by.relayed, 300) : rate(by.unknown, 600),
    };
  }
  if (xs.length === 0) return { n: 0, head: null };
  const out = { n: xs.length };
  if (kind === 'rate') out.mean = round(mean(xs));
  else {
    out.p50 = round(pct(xs, 50));
    if (kind === 'time_p5') out.p5 = round(pct(xs, 5));
    else out.p90 = round(pct(xs, 90));
    out.mean = round(mean(xs));
  }
  if (xs.length < 10) out.every = xs.map((x) => round(x));
  out.head = kind === 'rate' ? out.mean : out.p50;
  return out;
}

function readPair(lines, args) {
  const spec = PHASES[args.phase];
  const { sessions, dropped, versions, effects } = fold(lines, args.phase, args.host, args.window);
  const all = [...sessions.values()].sort((a, b) => a.start - b.start);
  const runs = runsOf(all);
  const offRuns = runs.filter((r) => r.arm === 'off');
  const onRuns = runs.filter((r) => r.arm === 'on');
  const off = offRuns.flatMap((r) => r.sessions);
  const on = onRuns.flatMap((r) => r.sessions);
  const rounds = runs.map((r, k) => {
    const ws = r.sessions.flatMap((s) => s.windows);
    return {
      round: k + 1,
      arm: r.arm,
      from: iso(Math.min(...r.sessions.map((s) => s.start))),
      to: iso(Math.max(...r.sessions.map((s) => s.end))),
      sessions: r.sessions.map((s) => ({ id: last6(s.id), carrier: s.carrier, armFrom: s.armFrom, conflict: s.armConflict })),
      windows: ws.length,
      moving: ws.filter((w) => w.moving).length,
    };
  });
  const unarmed = all.filter((s) => s.arm === null);
  const seq = all.map((s) => s.arm ?? '?');
  const alternating = offRuns.length >= 2 && onRuns.length >= 2;
  const problems = [];
  const warnings = [];
  if (versions.size > 1) problems.push(`two builds in the window (${[...versions].join(', ')}): no pair (§14: one build)`);
  if (versions.size === 0) problems.push('no instrument line in the window');
  if (offRuns.length < 2) problems.push(`${offRuns.length} round(s) off: §14 needs two or more of each, alternating (a round is a run of sessions on one arm)`);
  if (onRuns.length < 2) problems.push(`${onRuns.length} round(s) on: §14 needs two or more of each, alternating (a round is a run of sessions on one arm)`);
  if (all.some((s) => s.armConflict)) problems.push('a session logged both arms: its arm is not one');
  // A phase whose pair a decision fixed in its own terms: the rounds and the context print, the verdict never says pair.
  if (spec.pairBy) problems.push(`${args.phase}'s pair is ${spec.pairBy}; this harness prints its rounds and context, not that pair`);
  if (unarmed.length > 0)
    warnings.push(`${unarmed.length} session(s) logged no arm (${unarmed.map((s) => `…${last6(s.id)}`).join(', ')}): left out of the rounds; a build older than the phase's field reads so`);
  for (const r of rounds) if (r.moving === 0) warnings.push(`round ${r.round} (${r.arm}) has no moving window: it reads nothing for a moving metric`);
  const metrics = [];
  for (const key of spec.metrics) {
    const m = METRICS[key];
    const read = (ss) => ss.flatMap((s) => s.windows.map(m.read));
    const before = statOf(m.kind, read(off), off);
    const after = statOf(m.kind, read(on), on);
    // spread: each round's own head statistic, over the run's sessions; the range within an arm
    const perRound = (rs) => rs.map((r) => statOf(m.kind, read(r.sessions), r.sessions).head).filter((x) => x !== null && Number.isFinite(x));
    const range = (xs) => (xs.length < 2 ? null : Math.max(...xs) - Math.min(...xs));
    const spreadOff = range(perRound(offRuns));
    const spreadOn = range(perRound(onRuns));
    const spread = Math.max(spreadOff ?? 0, spreadOn ?? 0);
    let change = null;
    let ratio = null;
    let verdict = 'no reading';
    if (before.head !== null && after.head !== null && before.head !== undefined && after.head !== undefined) {
      change = after.head - before.head;
      ratio = before.head === 0 ? null : (change / before.head) * 100;
      const better = m.better === 'lower' ? change < 0 : change > 0;
      if (change === 0) verdict = 'no change';
      else if (Math.abs(change) <= spread) verdict = 'inside spread: no gain';
      else verdict = better ? 'better, outside spread' : 'WORSE, outside spread';
    }
    if (spec.meaningChanged && spec.meaningChanged[key]) verdict = `meaning changed between the arms, so no change is read: ${spec.meaningChanged[key]}`;
    metrics.push({
      metric: key,
      label: m.label,
      unit: m.unit,
      better: m.better,
      before,
      after,
      change: round(change),
      change_pct: before.head === 0 ? 'no ratio: before is 0' : round(ratio, 1),
      spread: { off: round(spreadOff), on: round(spreadOn) },
      verdict,
    });
  }
  return {
    phase: args.phase,
    title: spec.title,
    switch: spec.switch,
    host: last6(args.host),
    window: `${iso(args.window.from)}..${iso(args.window.to)}`,
    load: args.load || '(not named: --load)',
    builds: [...versions],
    dropped,
    rounds,
    sequence: seq.join(' '),
    alternating,
    metrics,
    effects: [...effects].map(([line, n]) => ({ line, n })),
    external: spec.external,
    pair: problems.length === 0,
    problems,
    warnings,
  };
}

// ---------------------------------------------------------------- the hours (the delete gate's traffic)

/** The wire names this harness can read an arm for: a heartbeat field, or the per-session paths line. */
const FIELD_ARMS = ['capture_wait', 'capture_stage', 'encode_stage'];
// A field arm whose old path logs no such field, so a heartbeat without it is off (R8's old loop).
const ABSENT_OFF = ['encode_stage'];

/**
 * The moving hours of a window, by session (FR-167 D21: the delete gate's traffic is 20 moving hours on the new path
 * since the flip, of which forced sessions may supply any part). A session's moving seconds are its moving windows'
 * seconds, by the same rule as a pair's. With `sw`, each session's arm of that switch; with `rig`, the rig's own log
 * (one JSON line a session, `ui/e2e/rc-browser-class.spec.ts`), which adds what the daemon cannot see: the viewer's
 * `painted_by` and rank, by the session's last six.
 */
function readHours(lines, args) {
  const sw = args.switch || null;
  const spec = {
    switch: sw,
    arm: sw ? (FIELD_ARMS.includes(sw) ? { field: sw, absent: ABSENT_OFF.includes(sw) ? 'off' : undefined } : { paths: true, defaultOnFrom: Object.values(PHASES).find((p) => p.switch === sw)?.arm.defaultOnFrom }) : null,
    lines: [HB_FFMPEG, HB_VP9],
  };
  const { sessions, dropped, versions } = fold(lines, spec, args.host, args.window);
  const rig = args.rig || new Map();
  // Each moving window as a span of time, so overlapping sessions (rc-rig.cjs --overlap-s) count their moving time once.
  // A DC follower (a second session on a shared encoder, media_share.rs) runs no pump of its own and logs no heartbeat,
  // so only a `<video>` session or one with shared_encoder off is counted twice by the sums; the clock's figures never.
  const spans = { all: [], rig: [], on: [], off: [], unknown: [] };
  for (const s of sessions.values()) {
    const inRig = rig.has(last6(s.id));
    const arm = sw ? ({ on: 'on', off: 'off' }[s.arm] ?? 'unknown') : null;
    for (const w of s.windows) {
      if (!w.moving) continue;
      const span = [w.ts - w.seconds * 1000, w.ts];
      spans.all.push(span);
      if (inRig) spans.rig.push(span);
      if (arm) spans[arm].push(span);
    }
  }
  const wallH = (xs) => round(unionSeconds(xs) / 3600, 2);
  const rows = [...sessions.values()]
    .sort((a, b) => a.start - b.start)
    .map((s) => {
      const moving = s.windows.filter((w) => w.moving);
      const r = rig.get(last6(s.id));
      return {
        session: last6(s.id),
        from: iso(s.start),
        to: iso(s.end),
        build: s.version ?? null,
        pump: s.pump,
        carrier: s.carrier,
        arm: sw ? s.arm ?? '?' : null,
        windows: s.windows.length,
        moving_windows: moving.length,
        moving_s: round(moving.reduce((a, w) => a + w.seconds, 0), 0),
        session_s: round(s.windows.reduce((a, w) => a + w.seconds, 0), 0),
        painted_by: r ? r.painted_by ?? null : null,
        rank: r ? r.rank ?? null : null,
        rig: !!r,
      };
    });
  const sum = (xs) => round(xs.reduce((a, r) => a + r.moving_s, 0) / 3600, 2);
  const byArm = sw ? { on: sum(rows.filter((r) => r.arm === 'on')), off: sum(rows.filter((r) => r.arm === 'off')), unknown: sum(rows.filter((r) => r.arm === '?')) } : null;
  const vp9 = rows.filter((r) => r.pump === 'vp9');
  return {
    host: last6(args.host),
    window: `${iso(args.window.from)}..${iso(args.window.to)}`,
    switch: sw,
    builds: [...versions],
    dropped,
    sessions: rows,
    moving_h: sum(rows),
    moving_h_by_arm: byArm,
    moving_h_rig: sum(rows.filter((r) => r.rig)),
    moving_h_wall: wallH(spans.all),
    moving_h_rig_wall: wallH(spans.rig),
    moving_h_by_arm_wall: sw ? { on: wallH(spans.on), off: wallH(spans.off), unknown: wallH(spans.unknown) } : null,
    moving_h_vp9_upper_bound: sum(vp9),
    notes: vp9.length
      ? ['the VP9 4:4:4 heartbeat counts no keepalive frames, so a still screen there reads moving: its hours are an upper bound (peer.rs, "VP9-444 DC pump heartbeat")']
      : [],
  };
}

/** The seconds a set of [from, to] spans covers, each instant once. */
function unionSeconds(spans) {
  const xs = spans.filter(([a, b]) => b > a).sort((p, q) => p[0] - q[0]);
  let total = 0;
  let cur = null;
  for (const [a, b] of xs) {
    if (!cur || a > cur[1]) {
      if (cur) total += cur[1] - cur[0];
      cur = [a, b];
    } else if (b > cur[1]) cur[1] = b;
  }
  if (cur) total += cur[1] - cur[0];
  return total / 1000;
}

function printHours(h) {
  const out = [];
  out.push(`rc-pair --hours, host …${h.host}, window ${h.window}${h.switch ? `, arm of ${h.switch}` : ''}`);
  out.push(`builds: ${h.builds.join(', ') || 'none'}; lines dropped: ${h.dropped.otherAgent} of another agent, ${h.dropped.outside} outside the window`);
  out.push('');
  out.push('| Session | From | To | Build | Pump | Carrier | Arm | Moving s / session s | painted_by | Rig |');
  out.push('|---|---|---|---|---|---|---|---|---|---|');
  for (const r of h.sessions)
    out.push(`| …${r.session} | ${r.from} | ${r.to} | ${r.build ?? '?'} | ${r.pump} | ${r.carrier ?? '?'} | ${r.arm ?? '—'} | ${r.moving_s} / ${r.session_s} | ${r.painted_by ?? '—'} | ${r.rig ? 'yes' : '—'} |`);
  out.push('');
  out.push(`moving hours: ${h.moving_h} in all, ${h.moving_h_rig} of them the rig's; on the clock, overlapping sessions counted once: ${h.moving_h_wall} in all, ${h.moving_h_rig_wall} the rig's${h.moving_h_by_arm ? `; by arm: on ${h.moving_h_by_arm.on}, off ${h.moving_h_by_arm.off}, no arm ${h.moving_h_by_arm.unknown}; by arm on the clock: on ${h.moving_h_by_arm_wall.on}, off ${h.moving_h_by_arm_wall.off}, no arm ${h.moving_h_by_arm_wall.unknown}` : ''}`);
  for (const n of h.notes) out.push(`note: ${n}`);
  return out.join('\n');
}

/** The rig's log: one JSON line a session; the last line for a session wins. */
function readRigLog(file) {
  const map = new Map();
  for (const raw of fs.readFileSync(file, 'utf8').split(/\r?\n/)) {
    const s = raw.trim();
    if (!s) continue;
    try {
      const o = JSON.parse(s);
      if (o && typeof o.session === 'string' && o.session) map.set(o.session.slice(-6), { painted_by: o.record?.painted_by, rank: o.record?.rank });
    } catch {
      /* not a session line */
    }
  }
  return map;
}

/**
 * The rig's log as Connects (#5012's first-attempt rate): one per line with a `connect` block (the spec writes it for a
 * Connect that never connected, too). A line from before the block existed is skipped and counted, and so is a Connect
 * the rig's own stop ended before it connected (`connect_error: 'stopped'`): neither says how the device answers.
 */
function readRigConnects(text) {
  const connects = [];
  let older = 0;
  let stopped = 0;
  for (const raw of text.split(/\r?\n/)) {
    const s = raw.trim();
    if (!s) continue;
    let o;
    try {
      o = JSON.parse(s);
    } catch {
      continue;
    }
    if (!o || typeof o !== 'object') continue;
    if (!o.connect || typeof o.connect !== 'object') {
      older++;
      continue;
    }
    if (o.connect_error === 'stopped') {
      stopped++;
      continue;
    }
    const c = o.connect;
    // The page renumbers its attempts when it resets its counter inside a Connect; a line written before the spec
    // counted by session too is read at least at the sessions it saw.
    const attempts = Number.isFinite(c.attempts) ? Math.max(c.attempts, Number.isFinite(c.sessions_seen) ? c.sessions_seen : 0) : null;
    connects.push({
      started: o.started ?? null,
      device: o.device ?? '?',
      device_version: o.device_version || '?',
      browser: o.project ?? '?',
      connected: !!o.connected,
      ms: Number.isFinite(c.click_to_connected_ms) ? c.click_to_connected_ms : null,
      attempts,
      inferred: !!c.attempts_inferred,
      overlapped: o.overlapped === true,
      gave_up: Array.isArray(c.gave_up)
        ? c.gave_up.map((g) => `${g.outcome ?? '?'}${g.error_code ? `:${g.error_code}` : ''}${g.stalled_at ? `@${g.stalled_at}` : ''}`)
        : [],
      error: o.connect_error ?? null,
    });
  }
  return { connects, older, stopped };
}

/**
 * The first-attempt rate, per device and build: of N Connects, how many connected on their first attempt, how many
 * needed a second session or more, how many never connected, and the click-to-connected time of those that did.
 * An overlapped Connect (the rig's `--overlap-s`: the device held a live session already, a warm device whose second
 * slot may still be held by an abandoned attempt) gets a row of its own and never counts toward the rate.
 */
function connectRate(connects, window) {
  const inWin = window ? connects.filter((c) => c.started && Date.parse(c.started) >= window.from && Date.parse(c.started) < window.to) : connects;
  const groups = new Map();
  for (const c of inWin) {
    const k = `…${c.device} ${c.device_version} ${c.browser}${c.overlapped ? ' overlapped' : ''}`;
    if (!groups.has(k)) groups.set(k, []);
    groups.get(k).push(c);
  }
  const rows = [...groups.entries()].map(([key, cs]) => {
    const ok = cs.filter((c) => c.connected);
    const ms = ok.map((c) => c.ms).filter((x) => x !== null).sort((a, b) => a - b);
    const retried = ok.filter((c) => (c.attempts ?? 1) > 1);
    return {
      key,
      overlapped: cs[0].overlapped,
      n: cs.length,
      first: ok.length - retried.length,
      second_or_more: retried.length,
      never: cs.length - ok.length,
      inferred: retried.filter((c) => c.inferred).length,
      ms_p50: ms.length ? pct(ms, 50) : null,
      ms_p90: ms.length ? pct(ms, 90) : null,
      ms_max: ms.length ? ms[ms.length - 1] : null,
      retried: retried.map((c) => ({ started: c.started, attempts: c.attempts, ms: c.ms, gave_up: c.gave_up })),
      failed: cs.filter((c) => !c.connected).map((c) => ({ started: c.started, error: c.error, gave_up: c.gave_up })),
    };
  });
  return { window: window ? `${iso(window.from)}..${iso(window.to)}` : 'all', rows };
}

function printConnects(r, older, stopped = 0) {
  const out = [];
  out.push(`first-attempt rate (#5012), Connects started in ${r.window}${older ? `; ${older} older log line(s) without a connect block left out` : ''}${stopped ? `; ${stopped} Connect(s) the rig's stop ended left out` : ''}`);
  out.push('');
  out.push('| Device, build, browser | Connects | First attempt | Second session or more | Never connected | Click to connected ms p50 / p90 / max |');
  out.push('|---|---|---|---|---|---|');
  for (const x of r.rows)
    out.push(`| ${x.key} | ${x.n} | ${x.first} | ${x.second_or_more}${x.inferred ? ` (${x.inferred} inferred)` : ''} | ${x.never} | ${x.ms_p50 ?? '—'} / ${x.ms_p90 ?? '—'} / ${x.ms_max ?? '—'} |`);
  for (const x of r.rows) {
    for (const c of x.retried) out.push(`  ${x.key}: ${c.started} took ${c.attempts} attempts, ${c.ms} ms; gave up on: ${c.gave_up.join(', ') || '(no record)'}`);
    for (const c of x.failed) out.push(`  ${x.key}: ${c.started} never connected (${c.error ?? '?'}); attempts' records: ${c.gave_up.join(', ') || 'none'}`);
  }
  if (r.rows.length === 0) out.push('(no Connect in the window)');
  out.push('');
  const cold = r.rows.filter((x) => !x.overlapped);
  out.push(`so: ${cold.map((x) => `${x.key}: ${x.second_or_more} of ${x.n} needed a second session, ${x.never} never connected`).join('; ') || 'nothing to say'}`);
  if (cold.length < r.rows.length) out.push('the overlapped rows met a device holding a live session already (a warm device): not the first-attempt rate');
  return out.join('\n');
}

// ---------------------------------------------------------------- output

function fmtStat(kind, s) {
  if (!s || s.n === 0) return '—';
  if (kind === 'freezes') {
    const parts = [];
    if (s.direct_per_10min !== null) parts.push(`${s.direct_per_10min}/10 min direct`);
    if (s.relayed_per_5min !== null) parts.push(`${s.relayed_per_5min}/5 min relayed`);
    if (s.unknown_per_10min !== null) parts.push(`${s.unknown_per_10min}/10 min carrier unknown`);
    return `${parts.join(', ') || '—'} (${s.moving_s} s moving)`;
  }
  if (kind === 'rate') return `mean ${s.mean} (n ${s.n})${s.every ? ` [${s.every.join(', ')}]` : ''}`;
  const tail = kind === 'time_p5' ? `p5 ${s.p5}` : `p90 ${s.p90}`;
  return `p50 ${s.p50}, ${tail} (n ${s.n})${s.every ? ` [${s.every.join(', ')}]` : ''}`;
}

function printText(r) {
  const out = [];
  out.push(`rc-pair ${r.phase} (${r.title}), switch ${r.switch}, host …${r.host}, window ${r.window}`);
  out.push(`load: ${r.load}`);
  out.push(`builds: ${r.builds.join(', ') || 'none'}; lines dropped: ${r.dropped.otherAgent} of another agent, ${r.dropped.outside} outside the window`);
  out.push(`sessions in time order: ${r.sequence || 'none'}`);
  out.push(`rounds (a round is a run of sessions on one arm): ${r.rounds.map((x) => x.arm).join(' ') || 'none'}${r.alternating ? ' — alternating, two or more of each' : ''}`);
  for (const x of r.rounds) {
    out.push(`  round ${x.round} ${x.arm} ${x.from}..${x.to}: ${x.sessions.length} session(s), ${x.windows} windows (${x.moving} moving)`);
    for (const s of x.sessions) out.push(`    …${s.id} carrier ${s.carrier ?? '?'}, arm by ${s.armFrom ?? '?'}${s.conflict ? ', BOTH ARMS' : ''}`);
  }
  for (const w of r.warnings) out.push(`note: ${w}`);
  if (PHASES[r.phase].effects) {
    out.push(`the path's own lines in the window (they name no session, so they are counted, not joined): ${r.effects.length === 0 ? 'none' : ''}`);
    for (const e of r.effects) out.push(`  ${e.n} × ${e.line}`);
  }
  out.push('');
  out.push('| Metric | Before (off) | After (on) | Change | % | Better | Spread off / on | Verdict |');
  out.push('|---|---|---|---|---|---|---|---|');
  for (const m of r.metrics) {
    const kind = METRICS[m.metric].kind;
    out.push(`| ${m.label} (${m.unit}) | ${fmtStat(kind, m.before)} | ${fmtStat(kind, m.after)} | ${m.change ?? '—'} | ${m.change_pct ?? '—'} | ${m.better} | ${m.spread.off ?? '—'} / ${m.spread.on ?? '—'} | ${m.verdict} |`);
  }
  out.push('');
  out.push(`Also owed for this pair, read off the logs: ${r.external.join('; ')}.`);
  out.push(r.pair ? 'VERDICT: a pair by FR-135 §14\'s method (one host, one build, one window, alternating, two rounds or more of each).' : `VERDICT: NOT a pair: ${r.problems.join('; ')}.`);
  return out.join('\n');
}

// ---------------------------------------------------------------- the API source

async function fetchApi(origin, tenant, host, env) {
  if (!/^[0-9a-f]{24}$/.test(tenant || '')) throw new Error('the org is not a 24-hex id: --tenant, RC_PAIR_TENANT or VMTEST_TENANT_ID');
  let token = env.RC_PAIR_TOKEN || '';
  if (!token) {
    const email = env.RC_PAIR_EMAIL || env.VMTEST_ADMIN_EMAIL || '';
    const password = env.RC_PAIR_PASSWORD || env.VMTEST_ADMIN_PASSWORD || '';
    if (!email || !password) throw new Error('no bearer: RC_PAIR_TOKEN, or RC_PAIR_EMAIL and RC_PAIR_PASSWORD, in the environment');
    const r = await fetch(`${origin}/api/auth/login`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ email, password }) });
    // Each request says its time and answer, so a read under a grant reports itself (never the bearer or an id whole).
    console.error(`sign-in: HTTP ${r.status} at ${new Date().toISOString()}`);
    if (!r.ok) throw new Error(`sign-in answered HTTP ${r.status}`);
    token = (await r.json()).access_token || '';
    if (!token) throw new Error('sign-in answered no access token');
  }
  // One GET and no retry: a read under a grant is one request.
  const r = await fetch(`${origin}/api/tenant/${tenant}/agent/${host}/logs?limit=500`, { headers: { Authorization: `Bearer ${token}` } });
  console.error(`logs GET (agent …${last6(host)}, limit 500): HTTP ${r.status} at ${new Date().toISOString()}`);
  if (!r.ok) throw new Error(`the logs read answered HTTP ${r.status}`);
  const doc = await r.json();
  console.error(`logs GET answered ${Array.isArray(doc.batches) ? doc.batches.length : '?'} batches`);
  return doc;
}

// ---------------------------------------------------------------- the self-test

function selfTest() {
  let fails = 0;
  const ok = (cond, what) => {
    if (!cond) {
      fails++;
      console.log(`FAIL ${what}`);
    } else console.log(`ok   ${what}`);
  };
  const HOST = '6a0000000000000000000001';
  const OTHER = '6a0000000000000000000002';
  const t0 = Date.parse('2026-12-15T21:00:00Z');
  const fixture = (opts) => {
    // 4 sessions, alternating, each 31 heartbeats 2 s apart; on = capture_stage true and faster
    const rows = [];
    const arms = opts.arms || ['off', 'on', 'off', 'on'];
    arms.forEach((arm, k) => {
      const sid = `69f00000000000000000000${k}`;
      const start = t0 + k * 5 * 60_000;
      const version = opts.versions ? opts.versions[k] : '0.4.248';
      const ps = opts.pathSwitch || 'copy_readback';
      if (opts.paths) rows.push({ ts: new Date(start - 500).toISOString(), msg: PATHS_LINE, fields: { session_id: sid, legacy: arm === 'off' ? `["${ps}"]` : '[]', canary: arm === 'on' ? `["${ps}"]` : '[]', refused: '[]', implied: '[]', from_env: '[]', unknown: '[]' }, agent_id: HOST, agent_version: version });
      rows.push({ ts: new Date(start - 200).toISOString(), msg: `${CARRIER_LINE} (FR-102 P9c)`, fields: { session_id: sid, carrier: k === 3 ? 'turn' : 'direct' }, agent_id: HOST, agent_version: version });
      let enc = 0;
      let cap = 0;
      let fr = 0;
      for (let i = 0; i <= 30; i++) {
        const fps = arm === 'on' ? 50 + (i % 3) : 38 + (i % 2);
        enc += fps * 2;
        cap += fps * 2;
        if (i % 10 === 5) fr += arm === 'on' ? 0 : 1;
        rows.push({
          ts: new Date(start + i * 2000).toISOString(),
          msg: `${HB_FFMPEG} (≈2s window)`,
          fields: {
            session_id: sid,
            frames_encoded: enc,
            frames_captured: cap,
            frames_empty: 0,
            frames_keepalive: 'Some(0)',
            window_ms: 'Some(2000)',
            avg_encode_ms: arm === 'on' ? 4.0 + (i % 2) * 0.2 : 5.0 + (i % 2) * 0.2,
            avg_capture_ms: arm === 'on' ? 2 : 6,
            avg_readback_ms: arm === 'on' ? 2.5 : 5.8,
            viewer_freezes: `Some(${fr})`,
            capture_stage: arm === 'on',
          },
          agent_id: HOST,
          agent_version: version,
        });
      }
    });
    rows.push({ ts: new Date(t0 + 60_000).toISOString(), msg: `${HB_FFMPEG} (≈2s window)`, fields: { session_id: 'x', frames_encoded: 1 }, agent_id: OTHER, agent_version: '0.4.248' });
    return rows.map((r) => linesOf(r, [])).flat();
  };
  const win = { from: t0 - 60_000, to: t0 + 60 * 60_000 };
  const a = readPair(fixture({}), { phase: 'R4b', host: HOST, window: win });
  ok(a.pair === true, 'R4b: four alternating sessions on one build read as a pair');
  ok(a.sequence === 'off on off on' && a.alternating, 'R4b: the arm comes from the heartbeat\'s capture_stage, in time order');
  ok(a.dropped.otherAgent === 1, 'a line of another agent is dropped and counted');
  const fpsM = a.metrics.find((m) => m.metric === 'fps_moving');
  ok(fpsM.before.p50 === 38 && fpsM.after.p50 === 51, `fps p50 off 38, on 51 (read ${fpsM.before.p50}, ${fpsM.after.p50})`);
  ok(fpsM.verdict === 'better, outside spread', `fps verdict better (read ${fpsM.verdict})`);
  const encM = a.metrics.find((m) => m.metric === 'encode_ms');
  ok(encM.before.p90 === 5.2 && encM.after.p90 === 4.2 && encM.change === -1, `encode p90 5.2 → 4.2, change -1 (read ${encM.before.p90}, ${encM.after.p90}, ${encM.change})`);
  const frM = a.metrics.find((m) => m.metric === 'freezes');
  // off: two direct sessions, 3 freezes each in 30 moving windows of 2 s: 6 in 120 s = 30 per 10 min
  ok(frM.before.direct_per_10min === 30 && frM.after.direct_per_10min === 0, `freezes off 30/10 min direct, on 0 (read ${frM.before.direct_per_10min}, ${frM.after.direct_per_10min})`);
  ok(frM.after.relayed_per_5min === 0 && frM.before.relayed_per_5min === null, 'the relayed session counts per 5 min, apart from the direct ones');
  ok(frM.change_pct !== null, 'freezes: a change against a before above zero has a ratio');
  const b = readPair(fixture({ versions: ['0.4.248', '0.4.248', '0.4.249', '0.4.249'] }), { phase: 'R4b', host: HOST, window: win });
  ok(b.pair === false && /two builds/.test(b.problems.join(' ')), 'two builds in the window are no pair');
  const c = readPair(fixture({ arms: ['off', 'off', 'on', 'on'] }), { phase: 'R4b', host: HOST, window: win });
  ok(c.pair === false && c.rounds.length === 2 && /1 round\(s\) off/.test(c.problems.join(' ')), 'off off on on is one round of each: no pair');
  const d = readPair(fixture({ arms: ['off', 'on', 'off'] }), { phase: 'R4b', host: HOST, window: win });
  ok(d.pair === false && /1 round\(s\) on/.test(d.problems.join(' ')), 'one round on is too few');
  const runs = readPair(fixture({ arms: ['off', 'off', 'on', 'off', 'on'] }), { phase: 'R4b', host: HOST, window: win });
  ok(runs.pair === true && runs.rounds.length === 4 && runs.rounds[0].sessions.length === 2, 'off off on off on: a reconnect inside round 1 is one round of two sessions, and the four rounds are a pair');
  const runFps = runs.metrics.find((m) => m.metric === 'fps_moving');
  ok(runFps.spread.off === 0 && runFps.before.n === 90, `a round's spread is over its run's windows (off spread ${runFps.spread.off}, n ${runFps.before.n})`);
  const noArm = fixture({ arms: ['off', 'on', 'off', 'on', 'on'] });
  for (const l of noArm) if (l.session === `69f00000000000000000000${4}`) delete l.f.capture_stage;
  const na = readPair(noArm, { phase: 'R4b', host: HOST, window: win });
  ok(na.pair === true && na.warnings.some((w) => /logged no arm/.test(w)) && na.rounds.length === 4, 'a session with no arm is left out of the rounds, with a note');
  const e = readPair(fixture({ paths: true }), { phase: 'R17-2', host: HOST, window: win });
  ok(e.pair === true && e.sequence === 'off on off on' && e.rounds[0].sessions[0].armFrom === 'paths line', 'R17-2: the arm comes from the paths line (canary on, legacy off)');
  const rb = e.metrics.find((m) => m.metric === 'readback_ms');
  ok(rb.before.p50 === 5.8 && rb.after.p50 === 2.5, `readback p50 5.8 → 2.5 (read ${rb.before.p50}, ${rb.after.p50})`);
  const f = readPair(fixture({}), { phase: 'R17-2', host: HOST, window: win });
  ok(f.sequence === 'off off off off' && f.pair === false, 'R17-2 with no paths line reads every session as the default, off: no pair');
  const r7 = readPair(fixture({ paths: true, pathSwitch: 'dc_sink' }), { phase: 'R7', host: HOST, window: win });
  ok(r7.sequence === 'off on off on' && r7.alternating && r7.pair === false && r7.problems.length === 1 && /D27/.test(r7.problems[0]), "R7: its rounds read, and the verdict is never a pair: R7's pair is FR-167 D27's");
  ok(['send_wait_ms', 'viewer_age_ms'].every((k) => /^meaning changed/.test(r7.metrics.find((m) => m.metric === k).verdict)), 'R7: send_wait and the viewer age change meaning between the arms, so no change is read on them');
  // FR-167 D38: `dc_sink` is new by default from 0.4.253. There an ON round names no key and logs no paths line, an OFF
  // round is `rc_media_legacy=dc_sink`, a line about another path leaves the default, and so does a held entry. On the
  // release before, no line is the old path.
  const flipRows = (version, edit) => {
    const rows = fixture({ paths: true, pathSwitch: 'dc_sink', versions: [version, version, version, version] });
    return rows.filter((l) => !l.msg.startsWith(PATHS_LINE) || edit(l.f, ['1', '3'].some((k) => l.session === `69f00000000000000000000${k}`)));
  };
  const r7seq = (version, edit) => {
    const r = readPair(flipRows(version, edit), { phase: 'R7', host: HOST, window: win });
    return `${r.sequence} (${r.rounds[1]?.sessions[0].armFrom})`;
  };
  const noKey = (f, on) => !on;
  ok(r7seq('0.4.253', noKey) === "off on off on (the build's default (on))", `R7 from 0.4.253: no key is on, legacy is off (read ${r7seq('0.4.253', noKey)})`);
  ok(r7seq('0.4.260', noKey).startsWith('off on off on') && r7seq('0.5.0', noKey).startsWith('off on off on'), 'R7 on a later release: the same');
  ok(r7seq('0.4.252', noKey).startsWith('off off off off'), `R7 on 0.4.252: no key is the old path (read ${r7seq('0.4.252', noKey)})`);
  const other = (f, on) => { if (on) f.canary = '["capture_wait"]'; return true; };
  ok(r7seq('0.4.253', other).startsWith('off on off on') && r7seq('0.4.252', other).startsWith('off off off off'), "R7: a paths line about another path leaves dc_sink to its build's default");
  const held = (f, on) => { if (on) { f.canary = '[]'; f.refused = '["dc_sink:crashed"]'; } return true; };
  ok(r7seq('0.4.253', held).startsWith('off on off on') && r7seq('0.4.252', held).startsWith('off off off off'), 'R7: a held entry goes to the default, on from 0.4.253 and off before');
  const both = (f, on) => { if (on) { f.legacy = '["dc_sink"]'; f.canary = '[]'; f.refused = '["dc_sink:legacy"]'; } return true; };
  ok(r7seq('0.4.253', both).startsWith('off off off off'), 'R7: legacy beats a canary and the default');
  const noBuild = flipRows('0.4.253', noKey);
  for (const l of noBuild) l.version = null;
  const nb = readPair(noBuild, { phase: 'R7', host: HOST, window: win });
  ok(nb.sequence === 'off off' || nb.warnings.some((w) => /logged no arm/.test(w)), 'R7 with no build named: a session with no key has no arm, never a guessed one');
  const hoursOn = readHours(flipRows('0.4.253', noKey), { switch: 'dc_sink', host: HOST, window: win });
  ok(JSON.stringify(hoursOn.sessions.map((r) => r.arm)) === '["off","on","off","on"]', `--hours --switch dc_sink reads the flipped default too (read ${JSON.stringify(hoursOn.sessions.map((r) => r.arm))})`);
  // R8 (#5003 review M1): every session's paths line names the canary, and the last one was refused at its start and
  // ran the old loop: its heartbeats carry no `encode_stage`, so it reads off, whatever its paths line asked.
  const r8rows = fixture({ paths: true, pathSwitch: 'encode_stage', arms: ['off', 'on', 'off', 'on', 'on'] });
  for (const l of r8rows) {
    if (l.msg.startsWith(PATHS_LINE)) l.f.canary = '["encode_stage"]';
    if (l.msg.startsWith(HB_FFMPEG) && ['1', '3'].some((k) => l.session === `69f00000000000000000000${k}`)) l.f.encode_stage = true;
  }
  const r8 = readPair(r8rows, { phase: 'R8', host: HOST, window: win });
  ok(r8.sequence === 'off on off on off' && r8.rounds[4].sessions[0].armFrom === 'heartbeat without encode_stage', `R8: the arm is the heartbeat's encode_stage, and a refused session reads off under its canary (read ${r8.sequence})`);
  // FR-167 D34 (#5035): R12's canary string names `high_refresh`, and its entry brings `one_clock`, listed `brought`,
  // never `canary`; such a session ran one clock, so D34's pair reads it on, as it reads a session that names it.
  const d34rows = fixture({ paths: true, pathSwitch: 'one_clock' });
  for (const l of d34rows)
    if (l.msg.startsWith(PATHS_LINE) && l.session === `69f00000000000000000000${3}`) {
      l.f.canary = '["capture_wait", "capture_stage", "dc_sink", "high_refresh"]';
      l.f.brought = '["one_clock"]';
    }
  const d34 = readPair(d34rows, { phase: 'D34', host: HOST, window: win });
  ok(d34.sequence === 'off on off on' && d34.pair === true, `D34: a session whose high_refresh entry brought one_clock reads on (read ${d34.sequence})`);
  ok(r7.metrics.find((m) => m.metric === 'fps_moving').verdict === 'better, outside spread', "R7: a metric whose meaning holds still reads its change");
  const narrow = readPair(fixture({}), { phase: 'R4b', host: HOST, window: { from: t0 + 6 * 60_000, to: t0 + 60 * 60_000 } });
  ok(narrow.rounds.length === 3 && narrow.dropped.outside > 0, 'lines outside the window are not read');
  ok(value('Some(2001)') === 2001 && value('None') === null && value('"hold"') === 'hold' && value({ $numberLong: '7' }) === 7, 'a ?Debug field and a bson number read as values');
  ok(names('["capture_wait", "capture_stage"]').join(',') === 'capture_wait,capture_stage', 'a ?Debug list reads as its names');
  ok(pct([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 90) === 9 && pct([5], 50) === 5, 'percentiles by nearest rank');
  const api = { batches: [{ agentId: HOST, agentVersion: '0.4.248', lines: [{ ts: '2026-12-15T21:00:02.000Z', level: 'INFO', target: 'roomlerd::peer', msg: `${HB_FFMPEG} (≈2s window)`, fields: { session_id: 'abc', frames_encoded: 10 } }] }] };
  const al = linesOf(api, []);
  ok(al.length === 1 && al[0].agent === HOST && al[0].version === '0.4.248' && al[0].session === 'abc', "the API's answer reads as lines with their agent, build and session");
  // A raw `agent_logs` row as mongosh's EJSON prints it (models/agent_log.rs: snake_case, bson ids and dates).
  const raw = { _id: { $oid: '6a00000000000000000000ff' }, tenant_id: { $oid: '6a00000000000000000000fe' }, source: 'agent', agent_id: { $oid: HOST }, session_id: 'b4tch', agent_version: '0.4.248', line_count: 2, created_at: { $date: '2026-12-15T21:00:05Z' }, lines: [{ ts: { $date: { $numberLong: String(t0 + 2000) } }, level: 'INFO', target: 'roomlerd::peer', msg: `${HB_FFMPEG} (≈2s window)`, fields: { session_id: 'abc', frames_encoded: { $numberLong: '10' } } }, { ts: { $date: '2026-12-15T21:00:03.500Z' }, level: 'INFO', target: 'roomlerd::x', msg: 'no session field' }] };
  const rl = linesOf(raw, []);
  ok(rl.length === 2 && rl[0].agent === HOST && rl[0].ts === t0 + 2000 && rl[0].session === 'abc' && num(rl[0].f.frames_encoded) === 10, "a raw row's bson id, date and number read as the API's do");
  ok(rl[1].session === 'b4tch', "a line with no session_id of its own takes its batch's");
  ok(carrierClass('overlay_direct') === 'direct' && carrierClass('overlay_turn') === 'relayed' && carrierClass('turn_local') === 'relayed' && carrierClass('unknown') === 'unknown', 'the carrier words read by exact class (overlay_direct is direct)');
  const merged = mergeLines(fixture({}), fixture({}));
  const once = fixture({});
  ok(merged.length === once.length, `two reads of the same lines merge to one copy (${merged.length} of ${once.length})`);
  const back = linesOf(rowOf(once[5]), []);
  ok(back.length === 1 && mergeLines([back[0]], [once[5]]).length === 1, 'a saved line reads back as the same line, to the millisecond');
  const withEffect = fixture({ paths: true }).concat(linesOf({ ts: new Date(t0 + 1000).toISOString(), msg: `${PHASES['R17-2'].effects[0].msg}: its CPU frames are read by this form`, fields: { form: 'copy_queue', why: 'proof passed' }, agent_id: HOST, agent_version: '0.4.248' }, []));
  // The hours: every heartbeat session, its moving seconds, its arm when a switch is named, the rig's log joined.
  const hrs = readHours(fixture({}), { host: HOST, window: win, switch: 'capture_stage', rig: new Map([['000000', { painted_by: 'dc', rank: 'one' }]]) });
  ok(hrs.sessions.length === 4 && hrs.sessions.every((s) => s.moving_s === 60) && hrs.moving_h === round(240 / 3600, 2), `--hours: four sessions of 60 moving s each (read ${hrs.sessions.map((s) => s.moving_s).join(', ')}, ${hrs.moving_h} h)`);
  ok(hrs.moving_h_by_arm.on === round(120 / 3600, 2) && hrs.sessions[0].painted_by === 'dc' && hrs.sessions[0].rig && hrs.moving_h_rig === round(60 / 3600, 2), "--hours: by arm, and the rig's log joined by the session's last six");
  ok(unionSeconds([[0, 10_000], [5_000, 15_000], [20_000, 21_000]]) === 16 && unionSeconds([]) === 0, 'overlapping moving spans count once (16 s of 21)');
  ok(hrs.moving_h_wall <= hrs.moving_h && hrs.moving_h_wall > 0, `--hours: the clock's moving hours never exceed the sum (${hrs.moving_h_wall} of ${hrs.moving_h})`);
  ok(hrs.moving_h_by_arm_wall.on > 0 && hrs.moving_h_by_arm_wall.on <= hrs.moving_h_by_arm.on && hrs.moving_h_by_arm_wall.off <= hrs.moving_h_by_arm.off, `--hours: by arm on the clock too, never above the arm's sum (on ${hrs.moving_h_by_arm_wall.on} of ${hrs.moving_h_by_arm.on})`);
  const still = fixture({}).map((l) => (l.msg.startsWith(HB_FFMPEG) && l.session === `69f00000000000000000000${1}` ? { ...l, f: { ...l.f, frames_keepalive: `Some(${num(l.f.frames_encoded) ? 200 : 0})` } } : l));
  const hs = readHours(still, { host: HOST, window: win });
  ok(hs.sessions[1].moving_s === 0 && hs.moving_h_by_arm === null, '--hours: keepalive frames are not motion (a window of keepalives reads still)');
  const ef = readPair(withEffect, { phase: 'R17-2', host: HOST, window: win });
  ok(ef.effects.length === 1 && ef.effects[0].n === 1 && /form=copy_queue/.test(ef.effects[0].line) && /1 × /.test(printText(ef)), "R17-2: the path's own line is counted by its form, and printed");
  const zero = statOf('rate', [0, 0], []);
  ok(zero.mean === 0, 'a rate of zero reads as zero');
  const txt = printText(a);
  ok(/VERDICT: a pair/.test(txt) && /\| real fps, moving windows/.test(txt), 'the text form prints the table and the verdict');
  // The first-attempt rate (#5012): per device and build, a Connect that took a second session, and one that never connected.
  const rigText = [
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.248', project: 'msedge', started: '2026-12-15T21:00:00.000Z', connected: '2026-12-15T21:00:02.000Z', connect: { click_to_connected_ms: 1500, attempts: 1, attempts_inferred: false, gave_up: [] } }),
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.248', project: 'msedge', started: '2026-12-15T22:00:00.000Z', connected: '2026-12-15T22:00:17.000Z', connect: { click_to_connected_ms: 16600, attempts: 2, attempts_inferred: false, gave_up: [{ attempt: 1, outcome: 'abandoned', stalled_at: 'ice_connected' }] } }),
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.248', project: 'msedge', started: '2026-12-15T23:00:00.000Z', connected: null, connect: { click_to_connected_ms: null, attempts: 3, gave_up: [{ attempt: 1, outcome: 'abandoned', error_code: null }, { attempt: 2, outcome: 'abandoned', error_code: null }, { attempt: 3, outcome: 'failed', error_code: 'agent_busy' }] }, connect_error: 'timeout_90s' }),
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.247', project: 'msedge', started: '2026-12-15T21:30:00.000Z', connected: '2026-12-15T21:30:01.000Z', connect: { click_to_connected_ms: 900, attempts: 1, gave_up: [] } }),
    JSON.stringify({ device: 'aaaaaa', session: 'oldone', record: {} }),
    'not json',
    // An overlapped Connect (the rig's --overlap-s): a warm device, a row of its own, never the rate.
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.248', project: 'msedge', overlapped: true, started: '2026-12-15T23:30:00.000Z', connected: '2026-12-15T23:30:20.000Z', connect: { click_to_connected_ms: 19000, attempts: 2, gave_up: [{ attempt: 1, outcome: 'failed', error_code: 'agent_busy' }] } }),
    // A Connect the rig's own stop ended: left out, and counted.
    JSON.stringify({ device: 'aaaaaa', device_version: '0.4.248', project: 'msedge', started: '2026-12-15T23:40:00.000Z', connected: null, connect: { click_to_connected_ms: null, attempts: 0, gave_up: [] }, connect_error: 'stopped' }),
  ].join('\n');
  const rcs = readRigConnects(rigText);
  ok(rcs.connects.length === 5 && rcs.older === 1 && rcs.stopped === 1, `the rig's log reads as Connects, an older line and a stopped Connect counted apart (${rcs.connects.length}, ${rcs.older}, ${rcs.stopped})`);
  const ov = connectRate(rcs.connects, null).rows.find((x) => x.overlapped);
  const ovText = printConnects(connectRate(rcs.connects, null), 1, 1);
  ok(ov && ov.n === 1 && / overlapped$/.test(ov.key) && !/overlapped: 1 of 1/.test(ovText.split('\n').find((l) => l.startsWith('so:'))) && /not the first-attempt rate/.test(ovText), 'an overlapped Connect: a row of its own, out of the "so" line');
  ok(/failed:agent_busy/.test(ovText) && /1 Connect\(s\) the rig's stop ended left out/.test(ovText), "a gave-up attempt prints its error code, and the stop's Connects are counted");
  const renum = readRigConnects(JSON.stringify({ device: 'b', device_version: 'v', project: 'p', started: 's', connected: 'c', connect: { click_to_connected_ms: 5, attempts: 1, sessions_seen: 2, gave_up: [] } }));
  ok(renum.connects[0].attempts === 2, 'a Connect whose attempts were renumbered reads at least at the sessions it saw');
  const rate = connectRate(rcs.connects, null);
  const r48 = rate.rows.find((x) => x.key.includes('0.4.248'));
  ok(r48 && r48.n === 3 && r48.first === 1 && r48.second_or_more === 1 && r48.never === 1 && r48.ms_max === 16600, 'first-attempt rate: of 3 Connects on 0.4.248, 1 first, 1 a second session, 1 never');
  ok(rate.rows.length === 3 && /0\.4\.248 msedge: 1 of 3 needed a second session, 1 never connected/.test(printConnects(rate, 0)), 'first-attempt rate: one row a build (and one for the overlapped), and the "k of N" line');
  const rateWin = connectRate(rcs.connects, { from: Date.parse('2026-12-15T21:15:00Z'), to: Date.parse('2026-12-15T22:30:00Z') });
  ok(rateWin.rows.reduce((a, x) => a + x.n, 0) === 2, 'first-attempt rate: a window counts the Connects started in it');
  // The Rust source: every name this reads must still be logged, or a rename reads as "no reading", silently.
  const root = path.resolve(__dirname, '..');
  const src = (p) => {
    try {
      return fs.readFileSync(path.join(root, p), 'utf8');
    } catch {
      return '';
    }
  };
  const peer = src('agents/roomlerd/src/peer.rs');
  const paths = src('agents/roomlerd/src/media_paths.rs');
  const carrier = src('agents/roomlerd/src/session_carrier.rs');
  if (peer && paths && carrier) {
    ok(peer.includes(`"${HB_FFMPEG} (≈2s window)"`), 'peer.rs still logs the FFmpeg heartbeat');
    for (const k of ['frames_captured, frames_encoded', 'frames_empty', 'avg_capture_ms, avg_scale_ms, avg_encode_ms', 'avg_readback_ms', 'send_wait_avg_ms', 'frames_keepalive = ?', 'window_ms = ?', 'viewer_freezes = ?', 'capture_wait = pace_capture', 'capture_stage = stage.is_some()', 'viewer_age_ms = ?'])
      ok(peer.includes(k), `peer.rs's heartbeat still carries \`${k}\``);
    ok(paths.includes(`"${PATHS_LINE}"`), 'media_paths.rs still logs the per-session paths line');
    const stageHb = src('agents/roomlerd/src/peer/encode_stage_ffmpeg.rs');
    ok(stageHb.includes('encode_stage = true,') && stageHb.includes(`"${HB_FFMPEG} (≈2s window)"`) && !peer.includes('encode_stage = true,'), "R8's arm: only the encode stage's heartbeat carries `encode_stage`, the old loop's none");
    // R8 part 2 (#5004): the VP9-444 loop on the stage logs the old VP9 line's name and its counters as totals, with
    // `encode_stage = true`, so the pair reads VP9's arms as it reads FFmpeg's.
    const vp9Hb = src('agents/roomlerd/src/peer/vp9_stage.rs');
    ok(vp9Hb.includes('encode_stage = true,') && vp9Hb.includes(`"${HB_VP9} (encode stage, 2s window)"`) && vp9Hb.includes('frames_captured = self.frames_captured,') && peer.includes(`"${HB_VP9} (≈1s window)"`), "R8 part 2's arm: the VP9-444 stage's heartbeat is the old line's, with `encode_stage` and the counters as totals");
    // #5009 review m2: the fields whose meaning moved are the old line's again (session totals; every gate skip with
    // the sheds), and the stalls carry FFmpeg's stage line's names, which fr65-stall-census folds.
    for (const k of ['frames_skipped_backpressure = self.gate_skips + self.shed_total,', 'scene_change_keyframes = self.seen.scene_keyframes,', 'dims_swaps = self.dims_swaps,', 'pump_stalls = w.stalled_passes,', 'stage_events_lost = st.events_lost,'])
      ok(vp9Hb.includes(k), `R8 part 2's arm: the VP9-444 stage's heartbeat carries \`${k}\``);
    for (const k of ['legacy = ?names(&self.legacy)', 'canary = ?names(&self.canary)', 'refused = ?self.refused_wire()', 'implied = ?names(&self.implied)', 'brought = ?names(&self.brought)'])
      ok(paths.includes(k), `the paths line still carries \`${k}\``);
    for (const p of Object.values(PHASES)) {
      const wire = new RegExp(`=> "${p.switch}"`);
      const built = wire.test(paths);
      console.log(`info ${p.switch}: ${built ? 'named in media_paths.rs' : 'not named in media_paths.rs yet (a phase not built)'}`);
    }
    ok(carrier.includes(`"${CARRIER_LINE} (FR-102 P9c)"`) && carrier.includes('carrier = carrier.as_str()'), 'session_carrier.rs still logs the carrier line');
    // Every word `SessionCarrier::as_str` can log is in a freeze unit, or a new carrier's freezes read as "unknown".
    const words = [...carrier.matchAll(/SessionCarrier::\w+ => "([a-z_]+)"/g)].map((m) => m[1]);
    const unclassed = words.filter((w) => w !== 'unknown' && carrierClass(w) === 'unknown');
    ok(words.length >= 7 && unclassed.length === 0, `every carrier word the daemon logs has a freeze unit (${words.length} words${unclassed.length ? `; not classed: ${unclassed.join(', ')}` : ''})`);
    // A path neither key decided reads as its build's default, so the registry's `defaultOnFrom` names exactly the
    // paths this build runs by default: a flip that forgets it reads its ON rounds as off.
    // Read in `THIS_BUILD`: the first `new_by_default:` of the file is the struct's field, which names no path.
    const nbd = /const THIS_BUILD[\s\S]*?new_by_default:\s*([^,]+),/.exec(paths);
    const camel = (w) => w.replace(/(^|_)([a-z])/g, (_, __, c) => c.toUpperCase());
    const flipped = nbd ? Object.values(PHASES).filter((p) => nbd[1].includes(`${camel(p.switch)}.bit()`)).map((p) => p.switch) : null;
    const named = Object.values(PHASES).filter((p) => p.arm.defaultOnFrom).map((p) => p.switch);
    ok(flipped !== null && nbd[1].includes('.bit()') && flipped.join() === named.join(), `the registry's defaultOnFrom names the paths this build runs by default (build: ${flipped === null ? 'new_by_default not found' : flipped.join(', ') || 'none'}; registry: ${named.join(', ') || 'none'})`);
    const sources = { 'R17-2': src('agents/roomlerd/src/system_context/copy_readback.rs'), 'R17-3': src('agents/roomlerd/src/system_context/cross_adapter.rs') + src('agents/roomlerd/src/capture/pace.rs') };
    for (const [k, p] of Object.entries(PHASES))
      for (const e of p.effects || []) ok((sources[k] || '').includes(`"${e.msg}`) && new RegExp(`\\b${e.key}\\s*[=,]`).test(sources[k] || ''), `${k}'s line "${e.msg}" is still logged with \`${e.key}\``);
  } else console.log('skip the Rust source checks: not run from a checkout');
  // Never a secret in the output.
  const planted = 'eyJplantedTokenValue';
  ok(!printText(readPair(fixture({}), { phase: 'R4b', host: HOST, window: win, load: 'a lab guest' })).includes(planted), 'the output carries no token');
  console.log(fails === 0 ? 'self-test: all ok' : `self-test: ${fails} FAILED`);
  return fails === 0 ? 0 : 1;
}

// ---------------------------------------------------------------- main

function usage() {
  return [
    'usage: node scripts/rc-pair.cjs <phase> <switch> <window FROM..TO> --host HEX SOURCE [--load TEXT] [--json]',
    '       node scripts/rc-pair.cjs --hours <window FROM..TO> --host HEX SOURCE [--switch NAME] [--rig FILE] [--json]',
    '       node scripts/rc-pair.cjs --connects FILE... [--window FROM..TO] [--json]   (the rig\'s log: the first-attempt rate; the window only by --window)',
    '       node scripts/rc-pair.cjs --phases | --self-test',
    '  SOURCE: --api ORIGIN|env [--tenant HEX] [--save FILE]  or  --rows FILE...',
  ].join('\n');
}

/** The lines of a read: the API (merged into --save's file when given) or saved rows. */
async function readSource(opt, window) {
  if (opt.api) {
    const tenant = opt.tenant || process.env.RC_PAIR_TENANT || process.env.VMTEST_TENANT_ID || '';
    // `--api env`: the origin from RC_PAIR_API or VMTEST_SERVER, so a key file's value never reaches argv.
    const origin = opt.api === 'env' ? process.env.RC_PAIR_API || process.env.VMTEST_SERVER || '' : opt.api;
    if (!/^https?:\/\//.test(origin)) throw new UsageError('--api is an origin (https://…), or env with RC_PAIR_API or VMTEST_SERVER set');
    const doc = await fetchApi(origin.replace(/\/+$/, ''), tenant, opt.host, process.env);
    const fresh = linesOf(doc, []);
    const oldest = Math.min(...fresh.map((l) => l.ts).filter(Number.isFinite));
    // The API answers the newest 500 batches and no more: about 40 minutes of a session's uploads. A window longer
    // than that is read by running this with --save after each round: each run adds its lines to the file.
    const saved = opt.save && fs.existsSync(opt.save) ? readRowsFile(opt.save) : [];
    const lines = mergeLines(saved, fresh);
    const reach = Math.min(...lines.map((l) => l.ts).filter(Number.isFinite));
    if (Number.isFinite(reach) && reach > window.from)
      console.error(`note: the lines read reach back to ${iso(reach)} (this read: ${iso(oldest)}), after the window's start: the API answers its newest 500 batches only, so read with --save after each round`);
    if (opt.save) {
      fs.writeFileSync(opt.save, lines.map((l) => JSON.stringify(rowOf(l))).join('\n') + '\n');
      console.error(`saved ${lines.length} lines to ${opt.save} (${lines.length - saved.length} new)`);
    }
    return lines;
  }
  if (opt.rows.length > 0) {
    const lines = [];
    for (const f of opt.rows) lines.push(...readRowsFile(f));
    return lines;
  }
  throw new UsageError('a source: --api ORIGIN|env or --rows FILE...');
}

class UsageError extends Error {}

async function main(argv) {
  if (argv.includes('--self-test')) return selfTest();
  if (argv.includes('--phases')) {
    for (const [k, p] of Object.entries(PHASES))
      console.log(`${k}\t${p.switch}\t${p.arm.field ? `heartbeat field ${p.arm.field}` : 'the paths line'}\t${p.metrics.join(', ')}\t| also: ${p.external.join('; ')}\t| ${p.title}${p.pairBy ? `\t| its pair: ${p.pairBy}` : ''}`);
    return 0;
  }
  const pos = [];
  const opt = { rows: [] };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--host') opt.host = argv[++i];
    else if (a === '--api') opt.api = argv[++i];
    else if (a === '--tenant') opt.tenant = argv[++i];
    else if (a === '--rows') {
      while (argv[i + 1] && !argv[i + 1].startsWith('--')) opt.rows.push(argv[++i]);
    } else if (a === '--load') opt.load = argv[++i];
    else if (a === '--save') opt.save = argv[++i];
    else if (a === '--json') opt.json = true;
    else if (a === '--hours') opt.hours = argv[++i];
    else if (a === '--switch') opt.switch = argv[++i];
    else if (a === '--rig') opt.rig = argv[++i];
    else if (a === '--window') opt.window = argv[++i];
    else if (a === '--connects') {
      opt.connects = [];
      // Every following argument up to the next option is a file: a window is given only as --window FROM..TO.
      while (argv[i + 1] && !argv[i + 1].startsWith('--')) opt.connects.push(argv[++i]);
    } else pos.push(a);
  }
  // The first-attempt rate reads the rig's own log only: no host, no API.
  if (opt.connects) {
    const win = opt.window ? parseWindow(opt.window) : null;
    if (opt.connects.length === 0 || (opt.window && !win)) {
      console.error(usage());
      return 2;
    }
    const all = { connects: [], older: 0, stopped: 0 };
    for (const f of opt.connects) {
      const r = readRigConnects(fs.readFileSync(f, 'utf8'));
      all.connects.push(...r.connects);
      all.older += r.older;
      all.stopped += r.stopped;
    }
    const r = connectRate(all.connects, win);
    console.log(opt.json ? JSON.stringify(r, null, 2) : printConnects(r, all.older, all.stopped));
    return 0;
  }
  if (!/^[0-9a-f]{24}$/.test(opt.host || '')) {
    console.error(`--host is the agent id, 24 hex: §14 reads one host\n${usage()}`);
    return 2;
  }
  const winArg = opt.hours ?? pos[2];
  const window = parseWindow(winArg);
  if (!window) {
    console.error(`the window is FROM..TO in UTC with a date, e.g. 2026-12-15T21:00Z..2026-12-15T22:10Z: ${winArg}\n${usage()}`);
    return 2;
  }
  try {
    if (opt.hours !== undefined) {
      const known = Object.values(PHASES).map((p) => p.switch);
      if (opt.switch && !known.includes(opt.switch)) {
        console.error(`--switch is a path this harness reads an arm for: ${known.join(', ')}`);
        return 2;
      }
      const rig = opt.rig ? readRigLog(opt.rig) : undefined;
      const lines = await readSource(opt, window);
      const h = readHours(lines, { host: opt.host, window, switch: opt.switch, rig });
      if (opt.rig) {
        const rc = readRigConnects(fs.readFileSync(opt.rig, 'utf8'));
        h.first_attempt = connectRate(rc.connects, window);
        h.first_attempt_older_lines = rc.older;
        h.first_attempt_stopped = rc.stopped;
      }
      console.log(opt.json ? JSON.stringify(h, null, 2) : printHours(h) + (h.first_attempt ? `\n\n${printConnects(h.first_attempt, h.first_attempt_older_lines, h.first_attempt_stopped)}` : ''));
      return 0;
    }
    const [phase, sw] = pos;
    if (!phase || !sw) {
      console.error(usage());
      return 2;
    }
    const spec = PHASES[phase];
    if (!spec) {
      console.error(`unknown phase ${phase}: ${Object.keys(PHASES).join(', ')}`);
      return 2;
    }
    if (sw !== spec.switch) {
      console.error(`${phase}'s switch is ${spec.switch}, not ${sw}: a pair reads its own phase's arm only`);
      return 2;
    }
    const lines = await readSource(opt, window);
    const r = readPair(lines, { phase, host: opt.host, window, load: opt.load });
    console.log(opt.json ? JSON.stringify(r, null, 2) : printText(r));
    return r.pair ? 0 : 3;
  } catch (e) {
    if (e instanceof UsageError) {
      console.error(e.message);
      return 2;
    }
    throw e;
  }
}

if (require.main === module) {
  main(process.argv.slice(2)).then(
    (code) => process.exit(code),
    (e) => {
      console.error(`rc-pair: ${e && e.message ? e.message : e}`);
      process.exit(1);
    },
  );
}

module.exports = { readPair, readHours, readRigLog, readRigConnects, connectRate, linesOf, value, names, pct, PHASES, METRICS, parseWindow, mergeLines, carrierClass };
