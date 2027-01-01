#!/usr/bin/env node
// Tests of scripts/release.cjs: a real git repository with a real remote, and a stand-in for GitHub
// and the site. Each gate is shown holding once and refusing once.
//
//   node scripts/release-test.cjs
'use strict';
const assert = require('assert');
const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFileSync, spawn } = require('child_process');
const rel = require('./release.cjs');
const { sys, main } = rel;

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'release-test-'));
let n = 0;
const LOCK = (v) => `version = 4\n\n[[package]]\nname = "ours-a"\nversion = "${v}"\n\n[[package]]\nname = "ours-b"\nversion = "${v}"\n\n[[package]]\nname = "theirs"\nversion = "9.9.9"\nsource = "registry"\n`;
const NAMES = (kind, v) => [`${kind}-${v}-x86_64.msi`, `${kind}-${v}-x86_64.msi.sha256`, `${kind}-${v}-x86_64.deb`];

// One world a test: agent-v0.4.1 is published, master has one merged fix after it.
function world({ file = 'agents/roomlerd/src/peer.rs' } = {}) {
  const dir = path.join(root, String(n += 1));
  const git = (...a) => execFileSync('git', a, { cwd: path.join(dir, 'work'), encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] }).trim();
  fs.mkdirSync(path.join(dir, 'work'), { recursive: true });
  execFileSync('git', ['init', '-q', '--bare', path.join(dir, 'origin.git')]);
  git('init', '-q', '-b', 'master');
  for (const [k, v] of [['user.name', 'Test'], ['user.email', 'test@example.com'], ['core.autocrlf', 'false'], ['commit.gpgsign', 'false'], ['tag.gpgsign', 'false']]) git('config', k, v);
  git('remote', 'add', 'origin', path.join(dir, 'origin.git'));
  const put = (f, text) => { const p = path.join(dir, 'work', f); fs.mkdirSync(path.dirname(p), { recursive: true }); fs.writeFileSync(p, text); };
  const commit = (subject) => { git('add', '-A'); git('commit', '-q', '-m', subject); return git('rev-parse', 'HEAD'); };
  put('Cargo.toml', '[workspace.package]\nversion = "0.4.1"\n'); put('Cargo.lock', LOCK('0.4.1'));
  put('scripts/install.sh', 'sh\n'); put('scripts/install.ps1', 'ps1\n');
  put('.github/workflows/release-agent.yml', 'group: agent-test-build-\n');
  put('scripts/release.cjs', fs.readFileSync(path.join(__dirname, 'release.cjs')));
  commit('chore: bump workspace version to 0.4.1 (#1)');
  git('tag', '-a', 'agent-v0.4.1', '-m', 'roomlerd 0.4.1');
  put(file, 'fn fixed() {}\n');
  const base = commit('fix: a thing (#2)');
  git('push', '-q', 'origin', 'master', '--tags');

  const w = { dir, git, put, commit, base, said: [], runs: {}, jobs: {}, prs: [], vendor: ['a'], releases: {}, served: { 'install.sh': 'sh\n', 'install.ps1': 'ps1\n' }, feed: 'agent-v0.4.1', attested: true, dispatched: [], login: 'releaser', author: 'releaser' };
  const run = (wf, r) => { (w.runs[wf] ||= []).unshift({ databaseId: 100 + (n += 1), status: 'completed', conclusion: 'success', headBranch: 'master', event: 'push', createdAt: '2026-01-01T00:00:00Z', updatedAt: '2026-01-01T00:00:00Z', headSha: base, ...r }); return w.runs[wf][0]; };
  w.run = run;
  for (const wf of ['ci.yml', 'integration-tests.yml', 'installer-smoke.yml']) run(wf, {});
  for (const wf of ['release-agent.yml', 'release-setup.yml', 'release-tunnel.yml', 'promote.yml']) run(wf, { headBranch: 'v0.4.1', updatedAt: '2025-12-01T00:00:00Z' });
  w.releases['setup-v0.4.1'] = NAMES('roomler-setup', '0.4.1'); w.releases['agent-v0.4.1'] = NAMES('roomlerd', '0.4.1');

  sys.cwd = path.join(dir, 'work'); sys.stateDir = path.join(dir, 'state');
  sys.log = (m) => w.said.push(m); sys.sleep = async () => {};
  sys.fetchText = async (u) => Buffer.from(u.endsWith('latest-release') ? JSON.stringify([{ tag_name: w.feed }]) : w.served[u.split('/').pop()]);
  sys.disposition = async () => `attachment; filename="roomler-setup-${w.wizard || '0.4.1'}-x"`;
  sys.gh = (a, opt = {}) => {
    const arg = (k) => a[a.indexOf(k) + 1];
    const out = (v) => (opt.soft ? { ok: v !== null, out: v === null ? '' : v, err: v === null ? 'release not found' : '' } : v === null ? (() => { throw new rel.Stop(`gh ${a.join(' ')}`); })() : v);
    if (a[0] === 'run' && a[1] === 'list') return out(JSON.stringify((w.runs[arg('--workflow')] || []).filter((r) => (!a.includes('--branch') || r.headBranch === arg('--branch')) && (!a.includes('--event') || r.event === arg('--event')) && (!a.includes('--commit') || r.headSha === arg('--commit')))));
    if (a[0] === 'run' && a[1] === 'view') return out(JSON.stringify(arg('--json') === 'jobs' ? { jobs: w.jobs[a[2]] || [] } : Object.values(w.runs).flat().find((r) => String(r.databaseId) === a[2])));
    if (a[0] === 'workflow') { w.dispatched.push(a[2]); run(a[2], { event: 'workflow_dispatch', headBranch: arg('--ref'), headSha: git('ls-remote', 'origin', `refs/heads/${arg('--ref')}`).split('\t')[0], createdAt: '2026-01-02T00:00:00Z', updatedAt: '2026-01-02T00:20:00Z' }); return out(''); }
    if (a[0] === 'api' && a[1].includes('/artifacts')) return out(JSON.stringify({ artifacts: [{ name: 'windows-msi', digest: w.artifact || 'one', expired: false }] }));
    if (a[0] === 'api' && a[1] === 'user') return out(`${w.login}\n`);
    if (a[0] === 'api' && /\/commits\/[0-9a-f]{40}\/pulls$/.test(a[1])) return out(JSON.stringify([{ number: 1, title: 'chore: bump workspace version to 0.4.1', user: { login: w.author } }]));
    if (a[0] === 'api') return out(JSON.stringify([w.prs]));
    if (a[0] === 'run' && a[1] === 'download') { fs.writeFileSync(path.join(arg('-D'), 'roomlerd-0.4.2-x86_64.msi'), 'signed'); fs.writeFileSync(path.join(arg('-D'), 'roomlerd-0.4.2-perMachine-x86_64.msi'), 'signed for all'); return out(''); }
    if (a[0] === 'release' && a[1] === 'edit') { w.body = fs.readFileSync(arg('--notes-file'), 'utf8'); return out(''); }
    if (a[0] === 'release' && a[1] === 'view' && arg('--json') === 'body') return out(JSON.stringify({ body: w.body }));
    if (a[0] === 'release' && a[1] === 'view') {
      if (a[2].startsWith('vendored')) return out(JSON.stringify({ assets: w.vendor.map((name) => ({ name, size: 1, digest: 'd', updatedAt: 't' })) }));
      return out(w.releases[a[2]] ? (a.includes('--jq') ? 'false\n' : JSON.stringify({ isDraft: a[2] === w.draft, assets: w.releases[a[2]].map((name) => ({ name })) })) : null);
    }
    if (a[0] === 'release' && a[1] === 'download') { const d = arg('-D'), f = arg('-p'); fs.writeFileSync(path.join(d, f), 'msi'); fs.writeFileSync(path.join(d, `${f}.sha256`), `${w.badSum ? '0'.repeat(64) : crypto.createHash('sha256').update('msi').digest('hex')}  ${f}\n`); return out(''); }
    if (a[0] === 'attestation') return out(w.attested ? '' : null);
    if (a[0] === 'pr' && a[1] === 'create') { w.prCreated = fs.readFileSync(arg('--body-file'), 'utf8'); return out('https://github.com/x/y/pull/77\n'); }
    throw new Error(`the stand-in does not know: gh ${a.join(' ')}`);
  };
  w.remote = (ref) => git('ls-remote', 'origin', ref).split('\t')[0];
  w.state = () => JSON.parse(fs.readFileSync(path.join(sys.stateDir, '0.4.2.json'), 'utf8'));
  return w;
}
const refuses = (p, re) => assert.rejects(p, (e) => { assert.ok(e instanceof rel.Stop, String(e.stack)); assert.match(e.message, re); return true; });
const cutIt = async (w) => { await main(['cut', '--go']); return w.state(); };
const wizardOut = (w) => { w.releases['setup-v0.4.2'] = NAMES('roomler-setup', '0.4.2'); w.wizard = '0.4.2'; };

const tests = {
  'the version, the lock file and the paths': async () => {
    assert.equal(rel.nextVersion('0.4.262'), '0.4.263');
    assert.ok(rel.byVersion('0.4.99', '0.4.100') < 0);
    assert.deepEqual(rel.bumpLock(LOCK('0.4.1').replace(/\n/g, '\r\n'), '0.4.1', '0.4.2'), { text: LOCK('0.4.2').replace(/\n/g, '\r\n'), count: 2 });
    assert.throws(() => rel.bumpLock(LOCK('9.9.9'), '9.9.9', '9.9.10'), /registry crate/);
    const c = rel.classify(['docs/a.md', 'ui/src/x.vue', 'crates/api/src/lib.rs', 'crates/log-capture/src/lib.rs', 'scripts/signing/a.sh']);
    assert.deepEqual([c.shipped, c.checks], [[], []]);
    const kinds = (...files) => rel.classify(files).checks.map((k) => k.kind).join(' ');
    for (const f of ['agents/roomlerd/src/updater.rs', 'agents/roomlerd/src/win_service/mod.rs', 'agents/roomlerd/wix/main.wxs', 'agents/roomlerd/packaging/linux/postinst', 'agents/roomler-setup/src/main.rs', 'crates/boot-ops/src/lib.rs', 'crates/tunnel-core/src/pgp_verify.rs', 'crates/agent-core/src/machine_tree/held.rs', 'crates/localapi/src/update_push.rs', 'crates/fetch/src/lib.rs', 'crates/roomler-setup-core/src/lib.rs']) assert.match(kinds(f, 'agents/roomlerd/src/app.rs'), /^update-full/, f);
    for (const f of ['agents/roomlerd/src/win_service/mod.rs', 'agents/roomlerd/src/system_context/worker.rs', 'agents/roomlerd/wix-perMachine/main.wxs', 'agents/roomler-msi-ca/src/lib.rs', 'agents/roomlerd/src/updater.rs', 'agents/roomlerd/src/post_install/missing_service.rs', 'agents/roomlerd/src/install_detect/mod.rs', 'agents/roomlerd/src/held_files.rs', 'agents/roomlerd/src/held_release.rs', 'agents/roomlerdw/src/main.rs', 'crates/boot-ops/src/lib.rs']) assert.equal(kinds(f), 'update-full update-machine', f);
    for (const f of ['agents/roomler-setup/src/main.rs', 'agents/roomlerd/wix/main.wxs', 'crates/tunnel-core/src/dpkg.rs']) assert.equal(kinds(f), 'update-full', f);
    for (const f of ['agents/roomlerd/src/input/mod.rs', 'agents/roomlerd/src/peer.rs', 'agents/roomler-desktop/src/lib.rs', 'agents/roomlerd/src/old_folder_tests.rs', 'crates/tunnel-core/tests/a.rs', 'ui/src/x.vue']) assert.equal(kinds(f), '', f);
    for (const f of ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'scripts/install.sh', 'crates/tunnel-core/src/lib.rs', 'crates/tunnel-core/src/ctl_dns.rs', 'crates/agent-core/src/http.rs', 'crates/localapi/src/lib.rs', 'crates/remote_control/src/models.rs', 'crates/vendored/webrtc-ice/src/lib.rs', 'crates/a-new-crate/src/lib.rs', 'agents/roomlerd/src/encode/mod.rs', 'agents/roomlerd/src/files.rs', 'agents/roomlerd/src/a_new_module.rs', 'agents/roomlerd/src/ssh_service.rs', 'agents/roomlerd/src/app.rs', 'agents/a-new-program/src/main.rs']) assert.equal(kinds(f), 'update-short', `${f}: an unknown path asks for a check`);
    assert.equal(rel.classify(['crates/a-new-crate/src/lib.rs']).shipped.length, 1, 'an unknown crate counts as shipped');
  },
  'a whole release: cut, the wizard, the agent, the bump PR, verify': async () => {
    const w = world();
    assert.equal(await main(['plan']), true, w.said.join('\n'));
    await main(['cut']);
    assert.equal(w.remote('refs/heads/bump-0.4.2'), '', 'a dry run writes nothing');
    const s = await cutIt(w);
    assert.equal(w.remote('refs/heads/bump-0.4.2'), s.commit);
    assert.equal(w.git('rev-parse', `${s.commit}~1`), w.base);
    assert.equal(w.git('show', `${s.commit}:Cargo.lock`), LOCK('0.4.2').trim());
    assert.equal(w.git('status', '--porcelain'), '', 'the checkout is untouched');
    assert.deepEqual(w.dispatched, ['release-agent.yml', 'release-setup.yml']);
    // Master stays open: a merge after the cut changes nothing in the tag, and the bump PR names it.
    w.put('ui/x.vue', 'x'); w.commit('fix(ui): a later one (#3)'); w.git('push', '-q', 'origin', 'master');
    await refuses(main(['tag', 'agent', '--go']), /1 gate/);
    await main(['tag', 'setup']);
    assert.equal(w.remote('refs/tags/setup-v0.4.2'), '', 'a dry run tags nothing');
    await main(['tag', 'setup', '--go']);
    assert.equal(w.remote('refs/tags/setup-v0.4.2'), s.commit);
    await refuses(main(['tag', 'agent', '--go']), /1 gate/);
    wizardOut(w);
    await main(['tag', 'agent', '--go']);
    assert.equal(w.remote('refs/tags/agent-v0.4.2^{}'), s.commit);
    assert.match(w.prCreated, /- #2: fix: a thing\n/);
    assert.match(w.prCreated, /rides in the next release\*\*\n\n- #3: fix\(ui\): a later one/);
    assert.equal(w.state().bumpPr, 77);
    w.releases['agent-v0.4.2'] = NAMES('roomlerd', '0.4.2');
    await refuses(main(['verify']), /1 check/);
    w.feed = 'agent-v0.4.2';
    await main(['verify']);
    w.badSum = true; await refuses(main(['verify']), /1 check/); w.badSum = false;
    w.attested = false; await refuses(main(['verify']), /1 check/); w.attested = true;
    w.releases['agent-v0.4.2'].pop(); await refuses(main(['verify']), /1 check/);
  },
  'run does the whole of it': async () => {
    const w = world();
    const gh = sys.gh;
    sys.gh = (a, opt) => { if (a[0] === 'pr') { w.releases['agent-v0.4.2'] = NAMES('roomlerd', '0.4.2'); w.feed = 'agent-v0.4.2'; } return gh(a, opt); };
    const git = sys.git;
    sys.git = (a, opt) => { const r = git(a, opt); if (a[0] === 'push' && a[3].endsWith('setup-v0.4.2')) wizardOut(w); return r; };
    w.body = 'LIST';
    try { await main(['run', '--go']); } finally { sys.git = git; }
    assert.ok(w.state().verifiedAt);
    assert.match(w.body, /^## Notes for 0\.4\.2\n\n- A thing\. \(#2\)/);
  },
  'no cut on a base whose CI is not green': async () => {
    const w = world();
    w.run('ci.yml', { conclusion: 'failure' }); await refuses(main(['cut', '--go']), /ci\.yml.*failure/);
    w.run('ci.yml', { status: 'in_progress', conclusion: '' }); await refuses(main(['cut', '--go']), /in_progress/);
    w.run('ci.yml', {}); w.run('installer-smoke.yml', { conclusion: 'failure' }); await refuses(main(['cut', '--go']), /installer-smoke/);
    assert.equal(w.remote('refs/heads/bump-0.4.2'), '');
  },
  'CI of an older commit counts only when nothing but docs changed since': async () => {
    const w = world();
    w.put('docs/a.md', 'a'); w.commit('docs: a (#3)'); w.git('push', '-q', 'origin', 'master');
    assert.equal(await main(['plan']), true, w.said.join('\n'));
    w.put('agents/roomlerd/src/b.rs', 'b'); w.commit('fix: b (#4)'); w.git('push', '-q', 'origin', 'master');
    await refuses(main(['cut', '--go']), /ci\.yml.*changed since/);
  },
  'no cut for a change that no package holds': async () => {
    world({ file: 'ui/src/page.vue' });
    await refuses(main(['cut', '--go']), /a server roll is enough/);
  },
  'no cut beside another release, and a cut beside a test build or a reseed': async () => {
    const w = world();
    w.prs = [{ number: 9, title: 'chore: bump workspace version to 0.4.2' }]; await refuses(main(['cut', '--go']), /bump PR #9/); w.prs = [];
    const r = w.run('release-agent.yml', { status: 'in_progress', headBranch: 'agent-v0.4.1' }); await refuses(main(['cut', '--go']), /in_progress/);
    Object.assign(r, { headBranch: 'master', event: 'workflow_dispatch' }); await main(['cut']);
    Object.assign(r, { headBranch: 'field/x' }); await main(['cut']);
    // A branch from before the test builds had a lane of their own would cancel the rehearsal.
    w.git('checkout', '-q', '-b', 'old'); w.put('.github/workflows/release-agent.yml', 'group: one\n'); r.headSha = w.commit('old workflow'); w.git('checkout', '-q', 'master');
    await refuses(main(['cut', '--go']), /field\/x/);
  },
  'a change to the installer is not tagged without its full check, for this very commit': async () => {
    const w = world({ file: 'agents/roomlerd/wix/main.wxs' });
    const s = await cutIt(w);
    await refuses(main(['tag', 'setup', '--go']), /1 gate/);
    assert.ok(w.said.some((m) => /none is recorded/.test(m)));
    await refuses(main(['evidence', 'update-full', '--text', 'ok']), /at least 20/);
    await refuses(main(['evidence', 'update-full', '--text', 'RESULT RED: no daemon came up afterwards']), /no evidence/);
    await refuses(main(['evidence', 'update-full', '--text', 'RESULT NOT RUN: the guest does not answer']), /no evidence/);
    const seen = ['evidence', 'update-full', '--text', 'Windows 11: 0.4.1 took it by itself', '--sha256'];
    const sum = crypto.createHash('sha256').update('signed').digest('hex');
    await refuses(main([...seen, sum, '--commit', w.base]), /the candidate is/);
    await refuses(main([...seen, '0'.repeat(64)]), /other bytes/);
    await refuses(main(seen.slice(0, -1)), /--sha256/);
    await main([...seen, sum, '--commit', s.commit]);
    w.artifact = 'a second attempt'; await refuses(main(['tag', 'setup', '--go']), /1 gate/); w.artifact = 'one';
    await main(['tag', 'setup', '--go']);
    assert.equal(w.remote('refs/tags/setup-v0.4.2'), s.commit);
  },
  'the short check does for a start file, not for the installer': async () => {
    const sum = crypto.createHash('sha256').update('signed').digest('hex');
    const short = ['evidence', 'update-short', '--text', 'Windows 11: 0.4.1 took it by itself', '--sha256', sum];
    world({ file: 'agents/roomlerd/src/app.rs' }); await main(['cut', '--go']);
    await refuses(main(['tag', 'setup']), /1 gate/); await main(short); await main(['tag', 'setup']);
    world({ file: 'agents/roomlerd/wix/main.wxs' }); await main(['cut', '--go']);
    await main(short); await refuses(main(['tag', 'setup']), /1 gate/);
  },
  'a change to the service wants a check of each package, and one is never read as the other': async () => {
    const [user, machine] = ['signed', 'signed for all'].map((t) => crypto.createHash('sha256').update(t).digest('hex'));
    const seen = (kind, sum) => ['evidence', kind, '--text', 'Windows 11: 0.4.1 took it by itself', '--sha256', sum];
    const w = world({ file: 'agents/roomlerd/src/win_service/mod.rs' }); await main(['cut', '--go']);
    await refuses(main(['tag', 'setup']), /2 gate/);
    await refuses(main(seen('update-machine', user)), /update-machine is not for roomlerd-0\.4\.2-x86_64/);
    await refuses(main(seen('update-full', machine)), /update-full is not for .*perMachine/);
    await main(seen('update-full', user)); w.said.length = 0; await refuses(main(['tag', 'setup']), /1 gate/);
    assert.ok(w.said.some((m) => /update-machine is wanted .* none is recorded/.test(m)));
    await main(['status']); assert.ok(w.said.some((m) => /update-full, recorded; update-machine WANTED/.test(m)));
    await main(seen('update-machine', machine)); await main(['tag', 'setup']);
  },
  'the riders and their checks go back to the last release that was published': async () => {
    const w = world({ file: 'agents/roomlerd/src/updater.rs' });
    w.put('Cargo.toml', '[workspace.package]\nversion = "0.4.2"\n'); w.put('Cargo.lock', LOCK('0.4.2')); w.commit('chore: bump workspace version to 0.4.2 (#3)');
    w.git('tag', '-a', 'agent-v0.4.2', '-m', 'x');
    w.put('agents/roomlerd/src/peer.rs', 'y'); w.base = w.commit('fix: small (#4)'); w.git('push', '-q', 'origin', 'master', '--tags');
    for (const k of ['ci.yml', 'integration-tests.yml', 'installer-smoke.yml']) w.run(k, { headSha: w.base });
    const said = async () => { w.said.length = 0; await main(['plan']); return w.said.join('\n'); };
    const none = await said();
    assert.match(none, /NOTE agent-v0\.4\.2 is a tag without a published release/); assert.match(none, /published: 0\.4\.1/); assert.match(none, /update-machine is wanted/);
    w.releases['agent-v0.4.2'] = NAMES('roomlerd', '0.4.2');
    assert.match(await said(), /published: 0\.4\.2[^]*no update check by hand/);
    w.draft = 'agent-v0.4.2'; assert.match(await said(), /published: 0\.4\.1/); w.draft = null;
    const gh = sys.gh; sys.gh = (a, o) => (a[0] === 'release' && o && o.soft ? { ok: false, out: '', err: 'HTTP 502' } : gh(a, o));
    await refuses(main(['plan']), /cannot be read: HTTP 502/);
  },
  'a file that moved is judged by its old place too': async () => {
    const w = world(); w.put('agents/roomlerd/src/updater.rs', 'fn update() {}\n'.repeat(20)); w.commit('fix: it (#3)');
    w.git('tag', '-f', '-a', 'agent-v0.4.1', '-m', 'x'); w.git('push', '-q', '-f', 'origin', 'refs/tags/agent-v0.4.1');
    w.put('agents/roomlerd/src/input/x', ''); w.git('mv', 'agents/roomlerd/src/updater.rs', 'agents/roomlerd/src/input/moved.rs'); w.commit('refactor: move it (#4)'); w.git('push', '-q', 'origin', 'master');
    w.said.length = 0; await main(['plan']); assert.match(w.said.join('\n'), /update-full is wanted .*updater\.rs/);
  },
  'a wrong answer is not "nothing in flight"': async () => {
    const w = world(); const gh = sys.gh;
    for (const wf of ['release-agent.yml', 'release-setup.yml']) {
      sys.gh = (a, o) => (a[0] === 'run' && a[1] === 'list' && a.includes(wf) ? '[]' : gh(a, o)); await refuses(main(['plan']), /cannot be right/);
    }
    sys.gh = (a, o) => (a[0] === 'api' && a.includes('--paginate') ? '[]' : gh(a, o)); await refuses(main(['plan']), /cannot be right/);
    sys.gh = gh; assert.equal(await main(['plan']), true, w.said.join('\n'));
  },
  'an older green run does not stand in for a newer one that the list left out': async () => {
    const w = world(); const smoke = 'installer-smoke.yml';
    w.put('agents/roomlerd/src/input/y', 'y\n'); const newer = w.commit('fix: more (#3)');
    w.put('agents/roomlerd/src/input/z', 'z\n'); const base = w.commit('fix: and more (#4)'); w.git('push', '-q', 'origin', 'master');
    w.run('ci.yml', { headSha: base }); w.run('integration-tests.yml', { headSha: base });
    const going = w.run(smoke, { headSha: newer, status: 'in_progress', conclusion: '' });
    const gh = sys.gh; const short = (a, o) => { const r = gh(a, o); return a[0] === 'run' && a[1] === 'list' && a.includes(smoke) && !a.includes('--commit') ? JSON.stringify(JSON.parse(r).filter((x) => x.headSha !== newer)) : r; };
    const plan = async () => { w.said.length = 0; const ok = await main(['plan']); return [ok, w.said.join('\n')]; };
    for (const list of [gh, short]) {
      sys.gh = list; Object.assign(going, { status: 'in_progress', conclusion: '' });
      let [ok, said] = await plan(); assert.equal(ok, false, said); assert.match(said, new RegExp(`WAIT installer-smoke\\.yml: run ${going.databaseId} `));
      Object.assign(going, { status: 'completed', conclusion: 'failure' }); [ok, said] = await plan(); assert.equal(ok, false, said); assert.match(said, new RegExp(`run ${going.databaseId} .*ended failure`));
      going.conclusion = 'success'; [ok, said] = await plan(); assert.equal(ok, true, said); assert.match(said, new RegExp(`run ${going.databaseId} .*is green`));
    }
    // The base's own CI missing from the list, and an older one in its place that says nothing about the base.
    w.runs['ci.yml'].push({ ...w.runs['ci.yml'].pop(), conclusion: 'failure' });
    sys.gh = (a, o) => { const r = gh(a, o); return a[0] === 'run' && a[1] === 'list' && a.includes('ci.yml') && !a.includes('--commit') ? JSON.stringify(JSON.parse(r).filter((x) => x.headSha !== base)) : r; };
    { const [ok, said] = await plan(); assert.equal(ok, true, said); }
    // No commit behind the older one has a run of its own: the older one is the newest.
    sys.gh = gh;
    w.runs[smoke].shift(); const [ok, said] = await plan(); assert.equal(ok, true, said);
  },
  'who cuts, with which copy, and under which number': async () => {
    const w = world();
    w.login = 'somebody'; await refuses(main(['cut', '--go']), /another account/); w.login = 'releaser';
    await refuses(main(['cut', '--go', '--version', '0.4.0']), /not above the newest tag, agent-v0\.4\.1/);
    w.put('scripts/release.cjs', 'newer'); w.commit('ci: a newer script (#3)'); w.git('push', '-q', 'origin', 'master');
    await refuses(main(['cut', '--go', '--base', w.base]), /not master's/);
    assert.deepEqual([w.dispatched, w.remote('refs/heads/bump-0.4.2')], [[], '']);
  },
  'the login is asked again at each tag and at the notes': async () => {
    const w = world(); await cutIt(w); w.body = 'LIST';
    w.login = 'somebody';
    await refuses(main(['tag', 'setup', '--go']), /1 gate/); assert.ok(w.said.some((m) => /^STOP .*another account/.test(m)));
    await refuses(main(['notes', '--go']), /another account/); assert.equal(w.body, 'LIST');
    w.login = 'releaser'; await main(['tag', 'setup', '--go']);
  },
  'a cut that broke half way goes on, and starts nothing twice': async () => {
    const w = world(); const gh = sys.gh;
    sys.gh = (a, o) => { if (a[0] === 'workflow' && a[2] === 'release-setup.yml') throw new rel.Stop('gh: HTTP 502'); return gh(a, o); };
    await refuses(main(['cut', '--go']), /502/); const { commit } = w.state(); assert.equal(w.state().setupRun, undefined);
    sys.gh = gh; await main(['cut']); assert.deepEqual(w.dispatched, ['release-agent.yml'], 'a dry run starts nothing');
    const own = w.runs['release-agent.yml'][0]; own.status = 'in_progress'; // its own run is no obstacle; somebody else's is
    const theirs = w.run('release-agent.yml', { status: 'in_progress', event: 'workflow_dispatch', headBranch: 'bump-0.4.3' });
    await refuses(main(['cut', '--go']), /unfinished cut of 0\.4\.2 cannot go on: .*bump-0\.4\.3/); theirs.status = 'completed';
    w.prs = [{ number: 9, title: 'chore: bump workspace version to 0.4.3' }]; await refuses(main(['cut', '--go']), /cannot go on: bump PR #9/); w.prs = [];
    const { login } = w; w.login = 'somebody'; await refuses(main(['cut', '--go']), /cannot go on: gh is logged in as another account/); w.login = login;
    assert.deepEqual(w.dispatched, ['release-agent.yml'], 'and nothing was started');
    await main(['cut', '--go']); own.status = 'completed';
    assert.deepEqual(w.dispatched, ['release-agent.yml', 'release-setup.yml']);
    assert.equal(w.state().commit, commit); assert.ok(w.state().agentRun && w.state().setupRun);
    await refuses(main(['cut', '--go']), /on the remote already/); await main(['tag', 'setup']);
    // It started, and GitHub did not list it in time.
    const w2 = world(); const gh2 = sys.gh;
    sys.gh = (a, o) => (a[0] === 'run' && a[1] === 'list' && a.includes('release-setup.yml') && a.includes('bump-0.4.2') ? '[]' : gh2(a, o));
    await refuses(main(['cut', '--go']), /no release-setup\.yml run/); sys.gh = gh2; await main(['cut', '--go']);
    assert.deepEqual(w2.dispatched, ['release-agent.yml', 'release-setup.yml']); assert.ok(w2.state().setupRun);
  },
  'a HOLD stops both tags, and run waits for its end': async () => {
    const w = world(); await cutIt(w); const hold = path.join(sys.stateDir, 'HOLD');
    fs.writeFileSync(hold, 'a red laptop\n'); await refuses(main(['tag', 'setup', '--go']), /1 gate/); assert.ok(w.said.some((m) => /^STOP .*HOLD is there: a red laptop/.test(m)));
    fs.rmSync(hold); await main(['tag', 'setup', '--go']); wizardOut(w);
    fs.writeFileSync(hold, ''); await refuses(main(['tag', 'agent', '--go']), /1 gate/); assert.equal(w.remote('refs/tags/agent-v0.4.2'), '');
  },
  'run waits for a draft of the wizard and for a hold': async () => {
    const w = world(); const { gh, git } = sys; const hold = path.join(sys.stateDir, 'HOLD'); let slept = 0;
    sys.gh = (a, o) => { if (a[0] === 'pr') { w.releases['agent-v0.4.2'] = NAMES('roomlerd', '0.4.2'); w.feed = 'agent-v0.4.2'; } return gh(a, o); };
    sys.git = (a, o) => { const r = git(a, o); if (a[0] === 'push' && a[3].endsWith('setup-v0.4.2')) { wizardOut(w); w.draft = 'setup-v0.4.2'; slept = 0; } return r; };
    sys.sleep = async () => { slept += 1; if (slept === 3 && w.draft) { w.draft = null; fs.writeFileSync(hold, 'one more read\n'); } if (slept === 6) fs.rmSync(hold, { force: true }); };
    w.body = 'LIST';
    try { await main(['run', '--go']); } finally { sys.git = git; }
    assert.ok(w.state().verifiedAt); assert.ok(w.said.some((m) => /waiting for the hold to end/.test(m)));
  },
  'a push or a pull request that fails at the agent tag': async () => {
    const w = world(); await cutIt(w); await main(['tag', 'setup', '--go']); wizardOut(w); const { gh, git } = sys;
    sys.git = (a, o) => { if (a[0] === 'push') throw new rel.Stop('git push: no network'); return git(a, o); };
    try { await refuses(main(['tag', 'agent', '--go']), /no network/); } finally { sys.git = git; }
    sys.gh = (a, o) => (a[0] === 'pr' ? { ok: false, out: '', err: 'HTTP 502' } : gh(a, o));
    await refuses(main(['tag', 'agent', '--go']), /the tag IS pushed .*HTTP 502.*bump-0\.4\.2/);
    assert.equal(w.remote('refs/tags/agent-v0.4.2^{}'), w.state().commit);
  },
  'what stops a tag': async () => {
    const w = world();
    const s = await cutIt(w);
    const one = async (re) => { w.said.length = 0; await refuses(main(['tag', 'setup', '--go']), /gate/); assert.ok(w.said.some((m) => /^STOP/.test(m) && re.test(m)), `${re} in ${w.said.join('\n')}`); };
    const agent = w.runs['release-agent.yml'][0];
    agent.conclusion = 'failure'; await one(/ended failure/); agent.conclusion = 'success';
    agent.headSha = w.base; await one(/ran on/); agent.headSha = s.commit;
    w.vendor = ['a', 'b']; await one(/vendored/); w.vendor = ['a'];
    w.served['install.sh'] = 'older\n'; await one(/install\.sh/);
    await main(['tag', 'setup', '--scripts-differ', 'a comment only']); w.served['install.sh'] = 'sh\n';
    const p = w.run('promote.yml', { status: 'in_progress' }); await one(/promote/); p.status = 'completed';
    const late = w.run('release-agent.yml', { headBranch: 'master', event: 'workflow_dispatch', updatedAt: '2026-01-03T00:00:00Z' });
    await main(['tag', 'setup']);
    w.jobs[late.databaseId] = [{ steps: [{ name: 'Save cargo seed (new lockfile generation)', conclusion: 'success' }] }]; await one(/saved the seed/);
    w.jobs[late.databaseId][0].steps[0].conclusion = 'skipped'; await main(['tag', 'setup']);
    w.put('Cargo.toml', '[workspace.package]\nversion = "0.4.7"\n'); w.commit('chore: a clash (#5)'); w.git('push', '-q', 'origin', 'master'); await one(/no longer merges/);
    assert.equal(w.remote('refs/tags/setup-v0.4.2'), '');
  },
  'a commit under another identity is not pushed': async () => {
    const w = world();
    w.git('config', 'user.email', 'other@example.com');
    await refuses(main(['cut', '--go']), /identity/);
    assert.equal(w.remote('refs/heads/bump-0.4.2'), '');
  },
  'the notes: own words first, a title without them, and a second run replaces them': async () => {
    const w = world();
    assert.equal(rel.titleNote({ subject: 'fix(overlay): #12 #13 a pair finds its way (#14)', pr: 14 }), '- A pair finds its way. (#14)');
    w.put('ui/a.vue', 'a'); w.commit('fix(ui): on the page only (#3)');
    w.put('agents/roomlerd/src/ssh.rs', 'a'); w.commit('feat(ssh): in short words (#4)');
    w.put('agents/roomlerd/src/pty.rs', 'a'); w.base = w.commit('fix: nobody needs to know (#5)'); w.git('push', '-q', 'origin', 'master');
    for (const wf of ['ci.yml', 'integration-tests.yml', 'installer-smoke.yml']) w.run(wf, { headSha: w.base });
    await cutIt(w);
    const dir = path.join(sys.stateDir, 'notes'); fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir, '4.md'), '- **SSH is quicker.** (#4)\r\n'); fs.writeFileSync(path.join(dir, '5.md'), ''); fs.writeFileSync(path.join(dir, 'known.md'), '- One thing.');
    w.body = 'LIST';
    await main(['notes']); assert.equal(w.body, 'LIST', 'a dry run writes nothing');
    await main(['notes', '--go']);
    const want = '## Notes for 0.4.2\n\n- **SSH is quicker.** (#4)\n\n- A thing. (#2)\n\n**Known**\n\n- One thing.\n\n<!-- end of the notes -->\n\nLIST';
    assert.equal(w.body, want);
    await main(['notes', '--go']); assert.equal(w.body, want);
    w.body = 'x'.repeat(124000); await refuses(main(['notes', '--go']), /125,000/);
  },
  'an unknown option or command stops': async () => {
    await refuses(main(['cut', '--force']), /unknown option/);
    await refuses(main(['publish']), /usage/);
    await refuses(main(['run']), /pass --go/);
  },
};

// Each test is a process of its own (release.cjs keeps its doors to the world in one object), up to eight at a time.
const names = Object.keys(tests);
async function one(i) {
  try { await tests[names[i]](); console.log(`ok   ${names[i]}`); } catch (e) { process.exitCode = 1; console.log(`FAIL ${names[i]}\n${e.stack}`); }
  fs.rmSync(root, { recursive: true, force: true });
}
async function all() {
  fs.rmSync(root, { recursive: true, force: true });
  let next = 0, bad = 0;
  const lane = async () => {
    while (next < names.length) {
      const i = next; next += 1;
      const code = await new Promise((done) => spawn(process.execPath, [__filename, String(i)], { stdio: 'inherit' }).on('exit', done));
      if (code !== 0) bad += 1;
    }
  };
  await Promise.all(Array.from({ length: Math.min(8, Math.max(2, os.cpus().length)) }, lane));
  console.log(bad ? `${bad} of ${names.length} FAILED` : `all ${names.length} passed`);
  process.exitCode = bad ? 1 : 0;
}
if (process.argv[2] === undefined) all(); else one(Number(process.argv[2]));
