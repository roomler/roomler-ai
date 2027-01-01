#!/usr/bin/env node
// release.cjs: cut an agent release (the daemon and the setup wizard), whatever its version.
//
//   node scripts/release.cjs plan     [--base <sha>]        what would ride, and which gates hold. Reads only.
//   node scripts/release.cjs cut      [--base <sha>] [--go] the bump commit, its branch, both rehearsals
//   node scripts/release.cjs status                         where the round stands
//   node scripts/release.cjs evidence update-full|update-short|update-machine --sha256 <of the tested .msi> --text "<what was seen>"
//   node scripts/release.cjs tag setup|agent [--go]         the wizard's tag, then the agent's and the bump PR
//   node scripts/release.cjs verify                         what was published
//   node scripts/release.cjs notes    [--dir <folder>] [--go]  the words for people, above the release's PR list
//   node scripts/release.cjs run      [--base <sha>] --go   all of it, stopping at the first gate that does not hold
//
// Without --go, `cut`, `tag` and `notes` check everything and write nothing. A file HOLD in the state folder
// (~/.roomler-release) stops both tags; `run` waits while it is there. Its first line says why.
//
// The rules it encodes (docs/releasing.md):
//   - The tag goes on the REHEARSED commit: one bump commit on a commit of master. A merge after the cut
//     changes nothing in the release, so master stays open. The bump PR lists what merged meanwhile.
//   - The gate of a release is CI on its base, both rehearsals and the installer smoke, and the update checks
//     that its files ask for (FULL_CHECK, MACHINE_CHECK, CANNOT_STOP_AN_UPDATE): a device that cannot update
//     cannot be repaired by the next release.
//   - A field row belongs to the pull request, before its merge. It is no gate here.
//
// Every gate that cannot be read counts as not holding.
'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');
const { spawnSync } = require('child_process');

const REPO = process.env.ROOMLER_RELEASE_REPO || 'roomler/roomler-ai';
const SITE = process.env.ROOMLER_RELEASE_SITE || 'https://roomler.ai';
const VENDOR_RELEASE = 'vendored-ffmpeg-9.0.1';

// These install, replace, start or watch the daemon, or decide whether a release is taken: the FULL check.
// The shared crates' files are the ones that the updater calls or keeps its records through.
const FULL_CHECK = [
  /^agents\/roomlerd\/(wix|wix-perMachine|packaging)\//,
  /^agents\/roomlerd\/(Cargo\.toml|build\.rs)$/,
  /^agents\/roomlerd\/src\/(updater|update_holds|update_push|post_install|install_detect|install_cleanup|old_folder|held_files|held_release|replaced_binary|version_sweep|artifact_version|code_signature|service|win_service|system_context|supervision|macos_supervisor)(\.rs$|\/)/,
  /^agents\/(roomler-msi-ca|roomlerdw|roomler-setup)\//,
  /^crates\/(boot-ops|fetch|no-wait|roomler-setup-core)\//,
  /^crates\/tunnel-core\/src\/(pgp_verify|dpkg|child|env|liveness)(\.rs$|\/)/,
  /^crates\/agent-core\/src\/(machine_tree|logging|appdirs|config)(\.rs$|\/)/,
  /^crates\/localapi\/src\/update_push\.rs$/,
  /^\.github\/actions\/sign-windows\//,
  /^\.github\/workflows\/release-(agent|setup)\.yml$/,
];
// These take another road where the daemon is a service of the whole computer: an elevated start, the
// service's mode, repairs that do nothing for a per-user install. No check of the per-user package reaches
// that road, so they ask for one of their own, beside the full one.
const MACHINE_CHECK = [
  /^agents\/roomlerd\/wix-perMachine\//,
  /^agents\/roomlerd\/src\/(service|win_service|system_context|supervision|install_cleanup|updater|update_holds|update_push|post_install|install_detect|held_files|held_release|replaced_binary)(\.rs$|\/)/,
  /^agents\/(roomler-msi-ca|roomlerdw)\//,
  /^crates\/boot-ops\//,
];
const CHECKS = ['update-full', 'update-short', 'update-machine'];
// Every other file of a package, a new one too, asks for the SHORT check: one device takes the release by
// its own updater and runs it. Only these do not: other programs, tests, and what a session does that
// neither runs before the first connection nor counts as live work, which puts an update off.
const CANNOT_STOP_AN_UPDATE = [
  /^agents\/(roomler-cli|roomler-cli-shim|roomler-desktop)\//,
  /^agents\/roomlerd\/(tests|examples)\//,
  /^crates\/([^/]+|vendored\/[^/]+)\/(tests|benches|examples)\//,
  /_tests\.rs$/,
  new RegExp(`^agents/roomlerd/src/(${[
    'apps', 'audio', 'audio_source', 'clipboard', 'consent', 'consent_relay', 'indicator', 'input',
    'displays', 'dpi', 'win32_monitors', 'xwayland', 'fp16', 'self_view', 'pty', 'ssh_end', 'ssh_origin', 'lock_on_end', 'lock_overlay', 'key_order',
    'media_deadline', 'media_delivery', 'media_inflight', 'media_pair_memory', 'media_paths', 'media_plan', 'media_probe', 'media_share', 'media_sink', 'media_train', 'media_window', 'rtp_playout',
    'peer', 'peer_auth', 'peer_close', 'rc_local_turn', 'rc_overlay', 'rc_transport', 'relay_probe', 'carrier_rank', 'probe_target',
    'session_carrier', 'session_idle', 'session_notices', 'session_policy', 'session_setup', 'session_setup_cells', 'session_table', 'session_telemetry',
  ].join('|')})(\\.rs$|/)`),
];
// What no package of the release holds. A path that no line names counts as shipped: Cargo.lock and the
// toolchain too, and scripts/install.sh, which the wizard carries on Linux and macOS.
const NOT_SHIPPED = [
  /^(docs|ui|files|k8s|\.github|\.claude)\//,
  /^scripts\/(?!install\.sh$)/,
  /^crates\/(api|db|services|modules|tests|derp-relay|log-capture)\//,
  /^[^/]+\.(md|yml|yaml)$/,
  /^(Dockerfile[^/]*|LICENSE[^/]*|\.[^/]+)$/,
];
const BUMP_TITLE = /bump workspace version/i;
const DOCS_ONLY = /^(docs\/|[^/]+\.md$)/;

class Stop extends Error {}
const stop = (m) => { throw new Stop(m); };

// ── the outside world, one object so that the tests can replace it ──────────
function exec(cmd, args, opt = {}) {
  const r = spawnSync(cmd, args, { encoding: 'utf8', maxBuffer: 1 << 28, ...opt, env: { ...process.env, ...opt.env } });
  if (r.error) stop(`${cmd} ${args[0]}: ${r.error.message}`);
  if (r.status !== 0 && !opt.soft) stop(`${cmd} ${args.slice(0, 3).join(' ')} ended ${r.status}: ${String(r.stderr).trim().slice(0, 400)}`);
  return opt.soft ? { ok: r.status === 0, out: r.stdout, err: r.stderr } : r.stdout;
}
const sys = {
  cwd: process.cwd(),
  stateDir: process.env.ROOMLER_RELEASE_STATE || path.join(os.homedir(), '.roomler-release'),
  git: (args, opt) => exec('git', args, { cwd: sys.cwd, ...opt }),
  gh: (args, opt) => exec('gh', args, opt),
  fetchText: async (url) => {
    const r = await fetch(url, { signal: AbortSignal.timeout(40000) });
    if (!r.ok) stop(`${url} answers HTTP ${r.status}`);
    return Buffer.from(await r.arrayBuffer());
  },
  disposition: async (url) => {
    const r = await fetch(url, { method: 'HEAD', signal: AbortSignal.timeout(40000) });
    return r.headers.get('content-disposition') || '';
  },
  sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
  log: (m) => console.log(m),
};
const ghJson = (args) => JSON.parse(sys.gh(args));
const git1 = (...a) => sys.git(a).trim();
const lines = (s) => s.split(/\r?\n/).filter(Boolean);
const stamp = () => new Date().toISOString().slice(0, 19) + 'Z';
const say = (m) => sys.log(m);

// ── pure parts ──────────────────────────────────────────────────────────────
const nextVersion = (v) => { const p = v.split('.').map(Number); p[2] += 1; return p.join('.'); };
const byVersion = (a, b) => { const x = a.split('.').map(Number), y = b.split('.').map(Number); return x[0] - y[0] || x[1] - y[1] || x[2] - y[2]; };

function workspaceVersion(cargoToml) {
  const m = [...cargoToml.matchAll(/^version = "(\d+\.\d+\.\d+)"\r?$/gm)];
  if (m.length !== 1) stop(`Cargo.toml has ${m.length} version lines, not 1`);
  return m[0][1];
}

// Only our own crates: an entry with a `source` is somebody else's.
function bumpLock(lock, from, to) {
  let n = 0;
  const out = lock.split(/(?=^\[\[package\]\]\r?$)/m).map((block) => {
    if (!new RegExp(`^version = "${from.replace(/\./g, '\\.')}"\\r?$`, 'm').test(block)) return block;
    if (/^source = /m.test(block)) stop(`a registry crate is at ${from} too: ${(block.match(/^name = .*/m) || ['?'])[0]}`);
    n += 1;
    return block.replace(`version = "${from}"`, `version = "${to}"`);
  }).join('');
  if (n < 2) stop(`Cargo.lock has ${n} workspace entries at ${from}`);
  return { text: out, count: n };
}

function classify(files) {
  const has = (list, f) => list.some((r) => r.test(f));
  const shipped = files.filter((f) => !has(NOT_SHIPPED, f));
  const full = files.filter((f) => has(FULL_CHECK, f) && !/_tests\.rs$/.test(f));
  const short = shipped.filter((f) => !has(CANNOT_STOP_AN_UPDATE, f));
  const checks = [{ kind: 'update-full', paths: full }, { kind: 'update-short', paths: full.length ? [] : short }, { kind: 'update-machine', paths: full.filter((f) => has(MACHINE_CHECK, f)) }];
  return { shipped, checks: checks.filter((c) => c.paths.length) };
}

const prNumber = (subject) => { const m = subject.match(/\(#(\d+)\)$/); return m ? Number(m[1]) : null; };
const renamed = (names, from, to) => names.map((n) => n.split(`-${from}-`).join(`-${to}-`)).sort();
const sameList = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

function prBody(s) {
  const li = (r) => `- ${r.pr ? `#${r.pr}: ` : ''}${r.subject.replace(/ \(#\d+\)$/, '').replace(/#(?=\d)/g, 'no. ')}`;
  return [
    `Workspace version ${s.prev} -> ${s.version}: \`Cargo.toml\` plus the ${s.lockCount} workspace entries in \`Cargo.lock\`. Nothing else.`, '',
    `\`setup-v${s.version}\` and \`agent-v${s.version}\` are tagged on this branch's rehearsed commit \`${s.commit.slice(0, 10)}\`, one bump commit on master \`${s.base.slice(0, 10)}\`.`, '',
    `- **Rehearsals:** release-agent ${s.agentRun} and release-setup ${s.setupRun}, both green.`,
    ...Object.entries(s.evidence || {}).map(([k, e]) => `- **${k}** (${e.at}): ${e.text}`),
    ...(s.scriptsDiffer ? [`- **Served install scripts differ from the tag's:** ${s.scriptsDiffer}`] : []), '',
    `**It carries**`, '', ...s.riders.map(li), '',
    ...(s.after.length ? ['**Merged after this base: it rides in the next release**', '', ...s.after.map(li)] : ['Nothing merged to master after this base.']), '',
  ].join('\n');
}

// ── state: one JSON file a version, outside the repository ──────────────────
const stateFile = (v) => path.join(sys.stateDir, `${v}.json`);
function save(s) {
  fs.mkdirSync(sys.stateDir, { recursive: true });
  fs.writeFileSync(stateFile(s.version), JSON.stringify(s, null, 2) + '\n');
}
function load(version) {
  if (!version) {
    const all = fs.existsSync(sys.stateDir) ? fs.readdirSync(sys.stateDir).map((f) => (f.match(/^(\d+\.\d+\.\d+)\.json$/) || [])[1]).filter(Boolean) : [];
    if (!all.length) stop(`no round in ${sys.stateDir}: run cut first`);
    version = all.sort(byVersion).pop();
  }
  if (!fs.existsSync(stateFile(version))) stop(`no round for ${version} in ${sys.stateDir}`);
  return JSON.parse(fs.readFileSync(stateFile(version), 'utf8'));
}

// ── readers ─────────────────────────────────────────────────────────────────
const isAncestor = (a, b) => sys.git(['merge-base', '--is-ancestor', a, b], { soft: true }).ok;
const remoteRefs = (...pats) => lines(sys.git(['ls-remote', 'origin', ...pats])).map((l) => l.split('\t'));
const log = (range) => lines(sys.git(['log', '--format=%H%x09%s', range])).map((l) => { const i = l.indexOf('\t'); const subject = l.slice(i + 1); return { sha: l.slice(0, i), subject, pr: prNumber(subject) }; })
  .filter((c) => !/^chore: bump workspace version to /.test(c.subject));

// Every agent tag, the newest first.
const agentTags = () => remoteRefs('refs/tags/agent-v*').filter(([, r]) => r.endsWith('^{}')).map(([sha, r]) => ({ sha, v: r.slice('refs/tags/agent-v'.length, -3) }))
  .filter((t) => /^\d+\.\d+\.\d+$/.test(t.v)).sort((a, b) => byVersion(b.v, a.v));

// A tag can have published nothing. What it carried has reached no device, and rides in the next release.
function previousRelease(tags) {
  for (const t of tags) {
    const r = sys.gh(['release', 'view', `agent-v${t.v}`, '-R', REPO, '--json', 'isDraft'], { soft: true });
    if (r.ok && !JSON.parse(r.out).isDraft) return t;
    if (!r.ok && !/release not found/i.test(r.err)) stop(`the release of agent-v${t.v} cannot be read: ${String(r.err).trim().slice(0, 200)}`);
    say(`NOTE agent-v${t.v} is a tag without a published release: what it carried counts as not released`);
  }
  return stop('no published agent release');
}

// With --no-renames a file that moved shows its old place too.
const changed = (a, b) => lines(sys.git(['diff', '--name-only', '--no-renames', a, b]));

function context(baseArg, versionArg) {
  sys.git(['fetch', '-q', 'origin', '+refs/heads/*:refs/remotes/origin/*']);
  const head = git1('rev-parse', 'origin/master');
  const base = baseArg ? git1('rev-parse', '--verify', `${baseArg}^{commit}`) : head;
  if (!isAncestor(base, head)) stop(`the base ${base} is not on origin/master`);
  const old = workspaceVersion(sys.git(['show', `${base}:Cargo.toml`]));
  const version = versionArg || nextVersion(old);
  const tags = agentTags();
  const prev = previousRelease(tags);
  sys.git(['fetch', '-q', 'origin', `refs/tags/agent-v${prev.v}`]);
  const riders = log(`${prev.sha}..${base}`);
  return { head, base, old, version, prev, newestTag: tags[0].v, riders, ...classify(changed(prev.sha, base)) };
}

const runs = (workflow, ...more) => ghJson(['run', 'list', '-R', REPO, '--workflow', workflow, '--json', 'databaseId,status,conclusion,headSha,headBranch,event,createdAt,updatedAt', ...more]);

// Each of these workflows has runs. A list without one is a wrong answer, not "nothing in flight".
const allRuns = (workflow, count) => { const r = runs(workflow, '-L', String(count)); return r.length ? r : stop(`GitHub lists no run of ${workflow}: that answer cannot be right`); };

// The newest finished-or-running push run of master that the base contains. For a workflow with a path
// filter that is the last commit it had anything to say about.
function masterCheck(workflow, base, exact) {
  let r = runs(workflow, '--branch', 'master', '--event', 'push', '-L', '40').find((x) => isAncestor(x.headSha, base));
  if (!r) return { ok: false, why: `${workflow}: no run on the base or before it` };
  // That list came without its newest runs twice on 2026-12-30: a green run of the day before stood in for one that was
  // still going, and one of weeks before for the base's own. So before an older run is judged, every commit behind it
  // is asked for a run of its own, the newest first.
  if (r.status === 'completed' && r.headSha !== base) {
    for (const sha of lines(sys.git(['rev-list', `${r.headSha}..${base}`]))) {
      const own = runs(workflow, '--branch', 'master', '--event', 'push', '--commit', sha, '-L', '5')[0];
      if (own) { r = own; break; }
    }
  }
  const at = `${workflow}: run ${r.databaseId} on ${r.headSha.slice(0, 10)}`;
  if (r.status !== 'completed') return { ok: false, pending: true, why: `${at} is ${r.status}` };
  if (r.conclusion !== 'success') return { ok: false, why: `${at} ended ${r.conclusion}` };
  if (exact && r.headSha !== base) {
    const f = changed(r.headSha, base).filter((x) => !DOCS_ONLY.test(x));
    if (f.length) return { ok: false, why: `${at} is not the base's, and ${f[0]} changed since` };
  }
  return { ok: true, why: `${at} is green` };
}
const baseChecks = (base) => [masterCheck('ci.yml', base, true), masterCheck('integration-tests.yml', base), masterCheck('installer-smoke.yml', base)];

// A test build on a branch is harmless once its workflow file gives it a lane of its own.
const hasOwnLane = (sha) => { const r = sys.git(['show', `${sha}:.github/workflows/release-agent.yml`], { soft: true }); return r.ok && r.out.includes('agent-test-build-'); };
// own: the commit of a cut that goes on, whose own runs are no obstacle to it.
function inFlight(stage, own) {
  const bad = [];
  for (const w of ['release-agent.yml', 'release-setup.yml', ...(stage === 'tag' ? ['release-tunnel.yml', 'promote.yml'] : [])]) {
    for (const r of allRuns(w, 20).filter((x) => x.status !== 'completed' && !(own && x.headSha === own))) {
      if (w === 'release-agent.yml' && r.event === 'workflow_dispatch' && r.headBranch !== 'master' && !r.headBranch.startsWith('bump-') && hasOwnLane(r.headSha)) continue;
      // The reseed after a release: a rehearsal takes its place in the same concurrency group.
      if (stage === 'cut' && w === 'release-agent.yml' && r.headBranch === 'master' && r.event !== 'push') continue;
      bad.push(`${w} run ${r.databaseId} (${r.headBranch}) is ${r.status}`);
    }
  }
  return bad;
}
function openBumpPrs() {
  const pages = ghJson(['api', '--paginate', '--slurp', `repos/${REPO}/pulls?state=open&per_page=100`]);
  if (!pages.length) stop('GitHub gives no page of open pull requests: that answer cannot be right');
  return pages.flat().filter((p) => BUMP_TITLE.test(p.title)).map((p) => `bump PR #${p.number} is open`);
}
const vendorAssets = () => ghJson(['release', 'view', VENDOR_RELEASE, '-R', REPO, '--json', 'assets']).assets.map((a) => `${a.name} ${a.size} ${a.digest} ${a.updatedAt}`).sort();
// The active login of gh is one for the whole computer and the repository is public: a pull request of the
// wrong account names it.
function loginGate(prevSha) {
  const by = ghJson(['api', `repos/${REPO}/commits/${prevSha}/pulls`]).filter((p) => BUMP_TITLE.test(p.title));
  if (by.length !== 1) return `the bump PR of the previous release is not found (${by.length}), so nothing says which account releases`;
  return sys.gh(['api', 'user', '--jq', '.login']).trim() === by[0].user.login ? null : `gh is logged in as another account than the author of bump PR #${by[0].number}`;
}
const identity = (sha) => git1('log', '-1', '--format=%an|%ae|%cn|%ce', sha);
const assetNames = (tag) => { const r = ghJson(['release', 'view', tag, '-R', REPO, '--json', 'isDraft,assets']); if (r.isDraft) stop(`${tag} is still a draft`); return r.assets.map((a) => a.name); };

async function servedScripts(commit) {
  const differ = [];
  for (const f of ['install.sh', 'install.ps1']) {
    const served = await sys.fetchText(`${SITE}/api/setup/${f}`);
    const blob = crypto.createHash('sha1').update(`blob ${served.length}\0`).update(served).digest('hex');
    if (blob !== git1('rev-parse', `${commit}:scripts/${f}`)) differ.push(f);
  }
  return differ;
}

// ── commands ────────────────────────────────────────────────────────────────
function report(c, checks, flight) {
  say(`next: ${c.version} on ${c.base} (published: ${c.prev.v})`);
  if (c.base !== c.head) say(`  master is ${log(`${c.base}..${c.head}`).length} commit(s) past this base; they ride in the next release`);
  say(`riders: ${c.riders.length}`);
  c.riders.forEach((r) => say(`  ${r.sha.slice(0, 10)} ${r.subject.slice(0, 120)}`));
  c.checks.forEach((k) => say(`${k.kind} is wanted before the tag (${k.paths.length} path(s), first ${k.paths[0]})`));
  if (!c.checks.length) say('no update check by hand: the installer smoke is enough');
  checks.forEach((k) => say(`${k.ok ? 'ok  ' : k.pending ? 'WAIT' : 'STOP'} ${k.why}`));
  flight.forEach((f) => say(`STOP ${f}`));
}

function cutGates(c) {
  const flight = [...inFlight('cut'), ...openBumpPrs()];
  if (remoteRefs(`refs/heads/bump-${c.version}`, `refs/tags/agent-v${c.version}`, `refs/tags/setup-v${c.version}`).length) flight.push(`a branch or a tag of ${c.version} is on the remote already`);
  if (byVersion(c.version, c.newestTag) <= 0) flight.push(`${c.version} is not above the newest tag, agent-v${c.newestTag}`);
  const own = git1('hash-object', '--path', 'scripts/release.cjs', __filename);
  if (own !== sys.git(['rev-parse', '-q', '--verify', `${c.head}:scripts/release.cjs`], { soft: true }).out.trim()) flight.push("this copy of the script is not master's, and its lists can be old: run master's own");
  const login = loginGate(c.prev.sha);
  if (login) flight.push(login);
  if (!c.shipped.length) flight.push(`nothing in ${c.prev.v}..base reaches a package: a server roll is enough`);
  return { checks: baseChecks(c.base), flight };
}

async function plan(o) {
  const c = context(o.base, o.version);
  const g = cutGates(c);
  report(c, g.checks, g.flight);
  const d = await servedScripts(c.base);
  if (d.length) say(`NOTE the served ${d.join(' and ')} differ(s) from the base's: roll the server first, or tag with --scripts-differ "<why>"`);
  const ok = g.checks.every((k) => k.ok) && !g.flight.length;
  say(ok ? 'READY to cut' : 'NOT ready to cut');
  return ok;
}

// The bump commit is written straight into the object store: no checkout is touched.
function bumpCommit(c) {
  const read = (f) => sys.git(['show', `${c.base}:${f}`]);
  const toml = read('Cargo.toml').replace(`version = "${c.old}"`, `version = "${c.version}"`);
  const lock = bumpLock(read('Cargo.lock'), c.old, c.version);
  const index = path.join(os.tmpdir(), `roomler-release-${process.pid}.index`);
  const env = { GIT_INDEX_FILE: index };
  try {
    sys.git(['read-tree', c.base], { env });
    for (const [f, text] of [['Cargo.toml', toml], ['Cargo.lock', lock.text]]) {
      const blob = sys.git(['hash-object', '-w', '--stdin'], { input: text }).trim();
      sys.git(['update-index', '--cacheinfo', `100644,${blob},${f}`], { env });
    }
    const tree = sys.git(['write-tree'], { env }).trim();
    const msg = `chore: bump workspace version to ${c.version}\n\nWorkspace version ${c.old} -> ${c.version}: Cargo.toml plus the ${lock.count} workspace\nentries in Cargo.lock. Nothing else.\n`;
    const commit = sys.git(['commit-tree', tree, '-p', c.base], { input: msg }).trim();
    const files = lines(sys.git(['diff', '--name-only', c.base, commit]));
    if (!sameList(files, ['Cargo.lock', 'Cargo.toml'])) stop(`the bump touches ${files.join(', ')}`);
    if (identity(commit) !== identity(c.prev.sha)) stop('the identity of this commit is not the one of the previous release: check git config user.name and user.email');
    return { commit, lockCount: lock.count };
  } finally { fs.rmSync(index, { force: true }); }
}

async function findRun(workflow, branch, sha) {
  for (let i = 0; i < 12; i += 1) {
    const r = runs(workflow, '--branch', branch, '-L', '5').find((x) => x.headSha === sha);
    if (r) return r.databaseId;
    await sys.sleep(10000);
  }
  return stop(`no ${workflow} run on ${branch} at ${sha.slice(0, 10)} after 2 min`);
}

// Both rehearsals of a cut. A run that is there already is taken, never started twice.
async function rehearse(s) {
  const branch = `bump-${s.version}`;
  for (const [key, w] of [['agentRun', 'release-agent.yml'], ['setupRun', 'release-setup.yml']]) {
    if (s[key]) continue;
    const there = runs(w, '--branch', branch, '-L', '5').find((x) => x.headSha === s.commit);
    if (!there) sys.gh(['workflow', 'run', w, '-R', REPO, '--ref', branch, '-f', `version=${s.version}`]);
    s[key] = there ? there.databaseId : await findRun(w, branch, s.commit);
    save(s);
  }
  say(`CUT ${s.version}: ${s.commit}, rehearsals ${s.agentRun} and ${s.setupRun} (${s.cutAt})`);
  return s;
}

// A cut that pushed its branch and then broke: the same commit goes on.
function halfCut(version) {
  if (!fs.existsSync(stateFile(version))) return null;
  const s = load(version);
  return !(s.agentRun && s.setupRun) && (remoteRefs(`refs/heads/bump-${version}`)[0] || [])[0] === s.commit ? s : null;
}

async function cut(o) {
  const c = context(o.base, o.version);
  const half = halfCut(c.version);
  if (half) {
    // Since it broke, somebody else can have started a run: ours would cancel it, or be cancelled by it.
    const bad = [loginGate(half.prevCommit), ...inFlight('cut', half.commit), ...openBumpPrs()].filter(Boolean);
    if (bad.length) stop(`the unfinished cut of ${half.version} cannot go on: ${bad[0]}`);
    say(`the cut of ${half.version} at ${half.commit.slice(0, 10)} is not finished`);
    if (o.go) return rehearse(half);
    say('(dry run: --go finishes it)');
    return null;
  }
  const g = cutGates(c);
  report(c, g.checks, g.flight);
  const bad = [...g.checks.filter((k) => !k.ok).map((k) => k.why), ...g.flight];
  if (bad.length) stop(`${bad.length} gate(s) do not hold; the first: ${bad[0]}`);
  const vendor = vendorAssets();
  if (!vendor.length) stop(`${VENDOR_RELEASE} lists no asset`);
  if (!o.go) { say('(dry run: --go cuts)'); return null; }
  const b = bumpCommit(c);
  const s = { version: c.version, prev: c.prev.v, prevCommit: c.prev.sha, base: c.base, ...b, riders: c.riders, after: [], checks: c.checks, vendor, evidence: {}, cutAt: stamp() };
  save(s);
  sys.git(['push', '-q', 'origin', `${b.commit}:refs/heads/bump-${c.version}`]);
  return rehearse(s);
}

const runView = (id) => ghJson(['run', 'view', String(id), '-R', REPO, '--json', 'status,conclusion,headSha,createdAt']);
function rehearsal(s, key) {
  if (!s[key]) return { ok: false, why: `${key} is not known: cut did not finish` };
  const r = runView(s[key]);
  if (r.headSha !== s.commit) return { ok: false, why: `${key} ${s[key]} ran on ${r.headSha}` };
  if (r.status !== 'completed') return { ok: false, pending: true, why: `${key} ${s[key]} is ${r.status}` };
  return { ok: r.conclusion === 'success', why: `${key} ${s[key]} ended ${r.conclusion}`, createdAt: r.createdAt };
}

// The full check holds the short one.
const recorded = (s, kind) => s.evidence[kind] || (kind === 'update-short' ? s.evidence['update-full'] : undefined);

// The digest of the rehearsal's Windows packages. A second attempt of a run signs again: other bytes.
function msiArtifact(s) {
  const a = ghJson(['api', `repos/${REPO}/actions/runs/${s.agentRun}/artifacts?per_page=100`]).artifacts.filter((x) => x.name === 'windows-msi' && !x.expired);
  return a.length === 1 && a[0].digest ? a[0].digest : stop(`run ${s.agentRun} has ${a.length} usable windows-msi artifact(s), not 1`);
}

function evidence(o) {
  const s = load(o.version);
  const kind = o._[1];
  if (!CHECKS.includes(kind)) stop(`evidence ${CHECKS.join(', or evidence ')}`);
  if (!o.text || o.text.length < 20) stop('--text says what was seen, on which system, in at least 20 characters');
  if (/\bRED\b|\bNOT ?RUN\b/.test(o.text)) stop('the text speaks of a red check, or of one that did not run: that is no evidence');
  if (o.commit && o.commit !== s.commit) stop(`the evidence is for ${o.commit}, the candidate is ${s.commit}`);
  if (!/^[0-9a-f]{64}$/.test(o.sha256 || '')) stop('--sha256 is the sum of the .msi that was tested, 64 characters');
  const artifact = msiArtifact(s);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'roomler-release-'));
  let tested;
  try {
    sys.gh(['run', 'download', String(s.agentRun), '-R', REPO, '-n', 'windows-msi', '-D', dir]);
    tested = fs.readdirSync(dir).filter((f) => f.endsWith('.msi')).find((f) => crypto.createHash('sha256').update(fs.readFileSync(path.join(dir, f))).digest('hex') === o.sha256);
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
  if (!tested) stop(`no package of rehearsal ${s.agentRun} has that sum: the check ran on other bytes`);
  if (/-perMachine-/.test(tested) !== (kind === 'update-machine')) stop(`${kind} is not for ${tested}`);
  s.evidence[kind] = { commit: s.commit, file: tested, sha256: o.sha256, artifact, text: o.text, at: stamp() };
  save(s);
  say(`${kind} recorded for ${tested} of ${s.commit}`);
}

// A later run that saved the cache seed replaces the build that the tag run reuses.
function seedKept(s, createdAt) {
  for (const r of allRuns('release-agent.yml', 40).filter((x) => x.updatedAt > createdAt && x.databaseId !== s.agentRun)) {
    const jobs = ghJson(['run', 'view', String(r.databaseId), '-R', REPO, '--json', 'jobs']).jobs;
    const saved = jobs.flatMap((j) => j.steps || []).filter((x) => /^Save cargo seed/.test(x.name) && x.conclusion && x.conclusion !== 'skipped');
    if (saved.length) return `release-agent run ${r.databaseId} (${r.headBranch}) saved the seed after the rehearsal: rehearse again`;
  }
  return null;
}

const held = () => { const f = path.join(sys.stateDir, 'HOLD'); return fs.existsSync(f) ? `${f} is there: ${lines(fs.readFileSync(f, 'utf8'))[0] || 'no reason given'}` : null; };

async function tagGates(s, stage, o) {
  const bad = [held(), loginGate(s.prevCommit)].filter(Boolean);
  const agent = rehearsal(s, 'agentRun');
  for (const r of [agent, rehearsal(s, 'setupRun')]) { say(`${r.ok ? 'ok  ' : 'STOP'} ${r.why}`); if (!r.ok) bad.push(r.why); }
  for (const c of s.checks) {
    const e = recorded(s, c.kind);
    if (!e) bad.push(`${c.kind} is wanted (${c.paths[0]}) and none is recorded`);
    else if (e.commit !== s.commit) bad.push(`${c.kind} is for ${e.commit}, the candidate is ${s.commit}`);
    else if (e.artifact !== msiArtifact(s)) bad.push(`${c.kind} is for other packages than rehearsal ${s.agentRun} holds now`);
    else say(`ok   ${c.kind} on ${e.file} (${e.sha256.slice(0, 12)}): ${e.text.slice(0, 120)}`);
  }
  if (!agent.ok) return bad;
  const seed = seedKept(s, agent.createdAt);
  if (seed) bad.push(seed);
  if (!sameList(vendorAssets(), s.vendor)) bad.push(`the assets of ${VENDOR_RELEASE} changed since the cut`);
  bad.push(...inFlight('tag'), ...openBumpPrs());
  sys.git(['fetch', '-q', 'origin', '+refs/heads/*:refs/remotes/origin/*']);
  if ((remoteRefs(`refs/heads/bump-${s.version}`)[0] || [])[0] !== s.commit) bad.push('the bump branch is not at the candidate');
  if (!sys.git(['merge-tree', '--write-tree', 'origin/master', s.commit], { soft: true }).ok) bad.push('the bump no longer merges into master: cut again on the new master');
  s.after = log(`${s.base}..origin/master`);
  const differ = await servedScripts(s.commit);
  if (differ.length && !o['scripts-differ']) bad.push(`the served ${differ.join(' and ')} differ(s) from the tag's: roll the server first, or pass --scripts-differ "<why>"`);
  s.scriptsDiffer = differ.length ? o['scripts-differ'] : undefined;
  if (remoteRefs(`refs/tags/agent-v${s.version}`).length) bad.push(`agent-v${s.version} is on the remote already`);
  const setup = (remoteRefs(`refs/tags/setup-v${s.version}`)[0] || [])[0];
  if (setup && setup !== s.commit) bad.push(`setup-v${s.version} is at ${setup}, not at the candidate`);
  if (stage === 'setup' && setup) bad.push(`setup-v${s.version} is pushed already: next is tag agent`);
  if (stage === 'agent') {
    const w = await wizardServed(s, setup);
    if (w) bad.push(w); else say('ok   the wizard is published and served');
  }
  return bad;
}

// The wizard goes first: a new install must never fetch an older wizard than the agent it installs.
async function wizardServed(s, setupTag) {
  if (!setupTag) return `setup-v${s.version} is not on the remote: tag setup comes first`;
  const view = sys.gh(['release', 'view', `setup-v${s.version}`, '-R', REPO, '--json', 'isDraft'], { soft: true });
  if (!view.ok || JSON.parse(view.out).isDraft) return `setup-v${s.version} is not published yet`;
  if (!sameList(renamed(assetNames(`setup-v${s.prev}`), s.prev, s.version), assetNames(`setup-v${s.version}`).sort())) return `setup-v${s.version} has other assets than setup-v${s.prev}`;
  for (const p of ['windows', 'linux', 'macos']) {
    const d = await sys.disposition(`${SITE}/api/setup/${p}`);
    if (!d.includes(`roomler-setup-${s.version}-`)) return `/api/setup/${p} does not serve ${s.version} yet (its cache lives 15 min)`;
  }
  return null;
}

async function tag(o) {
  const stage = o._[1];
  if (!['setup', 'agent'].includes(stage)) stop('tag setup, or tag agent');
  const s = load(o.version);
  const bad = await tagGates(s, stage, o);
  bad.forEach((b) => say(`STOP ${b}`));
  if (bad.length) stop(`${bad.length} gate(s) do not hold; nothing is tagged`);
  if (!o.go) { say(`(dry run: --go pushes ${stage}-v${s.version})`); return s; }
  save(s);
  if (stage === 'setup') {
    sys.git(['push', '-q', 'origin', `${s.commit}:refs/tags/setup-v${s.version}`]);
    say(`TAGGED setup-v${s.version} at ${stamp()}`);
    return s;
  }
  const name = `agent-v${s.version}`;
  // -f: the gate saw that the remote has none, so one that is here is left from a push that failed.
  sys.git(['tag', '-f', '-a', name, '-m', `roomlerd ${s.version}`, s.commit]);
  sys.git(['push', '-q', 'origin', `refs/tags/${name}`]);
  s.taggedAt = stamp();
  save(s);
  say(`TAGGED ${name} at ${s.taggedAt}`);
  const body = path.join(sys.stateDir, `${s.version}-pr-body.md`);
  fs.writeFileSync(body, prBody(s));
  const pr = sys.gh(['pr', 'create', '-R', REPO, '--base', 'master', '--head', `bump-${s.version}`, '--title', `chore: bump workspace version to ${s.version}`, '--body-file', body], { soft: true });
  s.bumpPr = Number((pr.out.match(/\/pull\/(\d+)/) || [])[1]) || stop(`the tag IS pushed and the release goes on, but there is no bump PR (${String(pr.err || pr.out).trim().slice(0, 200)}). Open it by hand: branch bump-${s.version}, text ${body}`);
  save(s);
  say(`BUMP PR #${s.bumpPr}: merge it as soon as its checks are green, then master is open again`);
  return s;
}

async function verify(o) {
  const s = load(o.version);
  const name = `agent-v${s.version}`;
  const want = renamed(assetNames(`agent-v${s.prev}`), s.prev, s.version);
  const got = assetNames(name).sort();
  const bad = [];
  const diff = [...want.filter((x) => !got.includes(x)).map((x) => `missing ${x}`), ...got.filter((x) => !want.includes(x)).map((x) => `new ${x}`)];
  if (diff.length) bad.push(`assets differ from agent-v${s.prev}'s: ${diff.join(', ')}`);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'roomler-release-'));
  try {
    for (const msi of got.filter((x) => x.endsWith('.msi'))) {
      sys.gh(['release', 'download', name, '-R', REPO, '-D', dir, '-p', msi, '-p', `${msi}.sha256`]);
      const sum = crypto.createHash('sha256').update(fs.readFileSync(path.join(dir, msi))).digest('hex');
      if (fs.readFileSync(path.join(dir, `${msi}.sha256`), 'utf8').slice(0, 64).toLowerCase() !== sum) bad.push(`${msi} is not what its .sha256 says`);
      if (!sys.gh(['attestation', 'verify', path.join(dir, msi), '--repo', REPO], { soft: true }).ok) bad.push(`${msi} has no verified attestation`);
    }
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
  const feed = (await sys.fetchText(`${SITE}/api/agent/latest-release`)).toString('utf8');
  const first = (feed.match(/"tag_name"\s*:\s*"([^"]+)"/) || [])[1];
  if (first !== name) bad.push(`the updater's feed serves ${first}`);
  bad.forEach((b) => say(`STOP ${b}`));
  if (bad.length) stop(`${name} is published and ${bad.length} check(s) do not hold`);
  s.verifiedAt = stamp();
  save(s);
  say(`VERIFIED ${name}: ${got.length} assets, sums and attestations right, the feed serves it (${s.verifiedAt})`);
}

// ── the words for people ────────────────────────────────────────────────────
// <pr>.md holds what changed for the people who use it, in their words; an empty one keeps the PR out.
// known.md is the list of known faults. Without a file, a fix or a feature that is in a package is named
// by its title.
const NOTES_END = '<!-- end of the notes -->';
const titleNote = (r) => `- ${r.subject.replace(/^\w+(\([^)]*\))?!?: /, '').replace(/ \(#\d+\)$/, '').replace(/^(#\d+ )+/, '').replace(/^./, (c) => c.toUpperCase())}. (#${r.pr})`;
function notesText(s, dir) {
  const read = (f) => { const p = path.join(dir, f); return fs.existsSync(p) ? fs.readFileSync(p, 'utf8').replace(/\r\n/g, '\n').trim() : null; };
  const own = [], titles = [];
  for (const r of s.riders.filter((x) => x.pr)) {
    const t = read(`${r.pr}.md`);
    if (t !== null) { if (t) own.push(t); } else if (/^(feat|fix|perf)\b/.test(r.subject) && classify(lines(sys.git(['diff-tree', '-r', '--no-commit-id', '--name-only', r.sha]))).shipped.length) titles.push(titleNote(r));
  }
  const known = read('known.md');
  return [`## Notes for ${s.version}`, ...own, ...(titles.length ? [titles.join('\n')] : []), ...(known ? ['**Known**', known] : []), NOTES_END].join('\n\n') + '\n\n';
}

function notes(o) {
  const s = load(o.version);
  const text = notesText(s, o.dir || path.join(sys.stateDir, 'notes'));
  say(text);
  if (!o.go) { say('(dry run: --go puts this above the list of the published release)'); return; }
  const login = loginGate(s.prevCommit);
  if (login) stop(login);
  const name = `agent-v${s.version}`;
  const now = ghJson(['release', 'view', name, '-R', REPO, '--json', 'body']).body.replace(/\r\n/g, '\n');
  const at = now.indexOf(NOTES_END);
  const body = text + (at < 0 ? now : now.slice(at + NOTES_END.length).trimStart());
  if (body.length > 124000) stop(`the release text would have ${body.length} characters, GitHub takes 125,000`);
  const f = path.join(sys.stateDir, `${s.version}-release-notes.md`);
  fs.writeFileSync(f, body);
  sys.gh(['release', 'edit', name, '-R', REPO, '--notes-file', f]);
  say(`NOTES are on ${name}`);
}

function status(o) {
  const s = load(o.version);
  say(`${s.version} at ${s.commit}, cut ${s.cutAt} on ${s.base.slice(0, 10)}, ${s.riders.length} rider(s)`);
  for (const k of ['agentRun', 'setupRun']) say(`  ${rehearsal(s, k).why}`);
  say(`  update checks: ${s.checks.map((c) => (recorded(s, c.kind) ? `${c.kind}, recorded` : `${c.kind} WANTED, none recorded`)).join('; ') || 'none wanted'}`);
  say(`  tagged: ${s.taggedAt || 'no'}; bump PR: ${s.bumpPr || 'none'}; verified: ${s.verifiedAt || 'no'}`);
}

async function waitFor(what, minutes, probe) {
  for (let i = 0; i <= minutes; i += 1) {
    const r = await probe();
    if (r.ok) return;
    if (!r.pending) stop(r.why);
    if (i % 5 === 0) say(`${stamp()} waiting for ${what}: ${r.why}`);
    await sys.sleep(60000);
  }
  stop(`${what}: not there after ${minutes} min`);
}

async function run(o) {
  if (!o.go) stop('run does the whole release: pass --go, or use plan');
  const s = await cut(o);
  const v = { ...o, version: s.version };
  for (const k of ['agentRun', 'setupRun']) await waitFor(k, 90, () => rehearsal(s, k));
  for (const c of s.checks) await waitFor(`evidence ${c.kind}`, 240, () => (recorded(load(s.version), c.kind) ? { ok: true } : { pending: true, why: `record it for ${s.commit.slice(0, 10)}` }));
  const noHold = () => waitFor('the hold to end', 720, () => { const h = held(); return h ? { pending: true, why: h } : { ok: true }; });
  await noHold();
  await tag({ ...v, _: ['tag', 'setup'] });
  await waitFor('the wizard', 60, async () => { const w = await wizardServed(s, s.commit); return w ? { pending: true, why: w } : { ok: true }; });
  // A reseed of the wizard may still run; the agent's tag waits for it.
  await waitFor('the release lanes', 60, () => { const f = inFlight('tag'); return f.length ? { pending: true, why: f[0] } : { ok: true }; });
  await noHold();
  await tag({ ...v, _: ['tag', 'agent'] });
  await waitFor('the publication', 60, () => (sys.gh(['release', 'view', `agent-v${s.version}`, '-R', REPO, '--json', 'isDraft', '--jq', '.isDraft'], { soft: true }).out || '').trim() === 'false' ? { ok: true } : { pending: true, why: 'not published yet' });
  await waitFor("the updater's feed", 20, async () => ((await sys.fetchText(`${SITE}/api/agent/latest-release`)).toString('utf8').includes(`"agent-v${s.version}"`) ? { ok: true } : { pending: true, why: 'the older release is served' }));
  await verify(v);
  notes(v);
}

function parse(argv) {
  const o = { _: [] };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--go') o.go = true;
    else if (['--base', '--version', '--text', '--commit', '--sha256', '--dir', '--scripts-differ'].includes(a)) { i += 1; if (argv[i] === undefined) stop(`${a} needs a value`); o[a.slice(2)] = argv[i]; }
    else if (a.startsWith('-')) stop(`unknown option ${a}`);
    else o._.push(a);
  }
  return o;
}

const COMMANDS = { plan, cut, status, evidence, tag, verify, notes, run };
async function main(argv) {
  const o = parse(argv);
  const f = COMMANDS[o._[0]];
  if (!f) stop(`usage: release.cjs ${Object.keys(COMMANDS).join('|')} (see the head of the file)`);
  return f(o);
}

module.exports = { sys, main, Stop, nextVersion, byVersion, workspaceVersion, bumpLock, classify, prNumber, renamed, prBody, titleNote };
if (require.main === module) {
  main(process.argv.slice(2)).then((r) => { if (r === false) process.exitCode = 1; })
    .catch((e) => { console.error(e instanceof Stop ? `STOP: ${e.message}` : e); process.exitCode = e instanceof Stop ? 1 : 2; });
}
