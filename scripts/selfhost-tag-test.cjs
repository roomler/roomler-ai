#!/usr/bin/env node
// #3401: scripts/selfhost-tag.cjs against a made-up registry and a made-up GitHub. It
// publishes nothing and asks no server. The two files it reads are this checkout's own, so a
// change to either line that the bump could no longer move fails here.
//
//   node scripts/selfhost-tag-test.cjs
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { main, COMPOSE, GUIDE, BRANCH, PROFILES } = require('./selfhost-tag.cjs');

const ROOT = path.join(__dirname, '..');
const OLD = 'v0.4.300';
const BY_HAND = '# a line a person added on the branch\n';
const NOW = Date.parse('2027-03-01T12:00:00Z');
const IMAGE = 'roomler/roomler-ai';
const real = { [COMPOSE]: fs.readFileSync(path.join(ROOT, COMPOSE), 'utf8'), [GUIDE]: fs.readFileSync(path.join(ROOT, GUIDE), 'utf8') };
const pinOf = (text) => /ROOMLER_IMAGE:-ghcr\.io\/[^:]+:([^}]+)\}/.exec(text)[1];
const at = (text, tag) => text.replaceAll(`${IMAGE}:${pinOf(real[COMPOSE])}`, `${IMAGE}:${tag}`);
const answer = (status, body, link) => new Response(JSON.stringify(body), { status, headers: link ? { link } : {} });

// releases: { tag: age in days, or { age, without: [profiles] , late: {profile: age} } }
function world({ pinned = OLD, releases, registry, pageOf = 1000, allowed = true, pulls = [], branchAt, hidden = 0, fail } = {}) {
  const w = { log: [], slept: 0, writes: [], dispatched: [], pulls, branch: null, commits: {}, runs: {} };
  const files = { [COMPOSE]: at(real[COMPOSE], pinned), [GUIDE]: at(real[GUIDE], pinned) };
  // The branch as an earlier run left it, with a person's line added to both files since.
  const trees = { base: files };
  if (branchAt) {
    w.branch = 'before';
    trees.before = Object.fromEntries([COMPOSE, GUIDE].map((f) => [f, `${BY_HAND}${at(real[f], branchAt)}`]));
  }
  const built = {};
  for (const [tag, spec] of Object.entries(releases ?? { [pinned]: 60 })) {
    const { age = spec, without = [], late = {} } = typeof spec === 'object' ? spec : {};
    for (const p of ['full', ...PROFILES]) {
      if (without.includes(p)) continue;
      built[p === 'full' ? tag : `${tag}-${p}`] = NOW - (late[p] ?? age) * 86400000;
    }
  }
  const tags = () => ['latest', 'hosted-20270228-0123abc', 'v0.4.999-amd64', 'v1.0.0-rc1', ...Object.keys(built).filter((t) => !(hidden > 0 && t === w.env.published))];

  const ghcr = (url) => {
    if (registry) return registry(url);
    if (url.pathname === '/token') return answer(200, { token: 'made-up' });
    const [, kind, ref] = /^\/v2\/roomler\/roomler-ai\/(tags|manifests|blobs)\/(.+)$/.exec(url.pathname);
    if (kind === 'tags') {
      const all = tags();
      hidden--;
      const from = Number(url.searchParams.get('last') ?? 0);
      const more = from + pageOf < all.length;
      return answer(200, { tags: all.slice(from, from + pageOf) }, more && `</v2/${IMAGE}/tags/list?last=${from + pageOf}&n=${pageOf}>; rel="next"`);
    }
    if (kind === 'blobs') return answer(200, { created: new Date(built[ref]).toISOString() });
    if (ref.startsWith('one/')) return answer(200, { config: { digest: ref.slice(4) } });
    return answer(200, { manifests: [{ platform: { os: 'unknown' }, digest: 'attestation' }, { platform: { os: 'linux' }, digest: `one/${ref}` }] });
  };

  const github = (url, { method, body }) => {
    const route = `${method} ${url.pathname.replace(`/repos/${IMAGE}`, '')}`;
    const sent = body && JSON.parse(body);
    if (method !== 'GET') w.writes.push(route);
    if (fail === route) return answer(500, { message: 'made-up fault' });
    let m;
    if (route === 'GET ') return answer(200, { default_branch: 'master' });
    if (route === 'GET /git/ref/heads/master') return answer(200, { object: { sha: 'base' } });
    if ((m = /^GET \/contents\/(.+)$/.exec(route))) return answer(200, { content: Buffer.from(trees[url.searchParams.get('ref')][m[1]]).toString('base64') });
    if ((m = /^GET \/git\/commits\/(\w+)$/.exec(route))) return answer(200, { tree: { sha: `tree of ${m[1]}` } });
    if (route === 'POST /git/trees') return (w.tree = sent), answer(201, { sha: 'tree' });
    if (route === 'POST /git/commits') {
      const sha = `commit${Object.keys(w.commits).length + 1}`;
      w.commits[sha] = sent;
      trees[sha] = Object.fromEntries(w.tree.tree.map((f) => [f.path, f.content]));
      return answer(201, { sha });
    }
    if (route === `GET /git/ref/heads/${BRANCH}`) return w.branch ? answer(200, { object: { sha: w.branch } }) : answer(404, {});
    if (route === 'POST /git/refs') {
      if (w.raced) {
        // The other run was a moment faster, with the same change.
        trees.other = trees[sent.sha];
        w.branch = 'other';
        return answer(422, { message: 'Reference already exists' });
      }
      w.branch = sent.sha;
      return answer(201, {});
    }
    if (route === `PATCH /git/refs/heads/${BRANCH}`) {
      if (sent.force && w.refuseForce) return answer(403, { message: 'made-up refusal' });
      if (!sent.force) assert.deepEqual(w.commits[sent.sha].parents, [w.branch], 'a move that is no fast-forward');
      w.branch = sent.sha;
      return answer(200, {});
    }
    if (route === 'GET /pulls') return answer(200, w.pulls);
    if (route === 'POST /pulls') {
      if (!allowed) return answer(403, { message: 'GitHub Actions is not permitted to create or approve pull requests.' });
      if (w.raced) return answer(422, { message: 'Validation Failed', errors: [{ message: `A pull request already exists for roomler:${BRANCH}.` }] });
      const pr = { number: w.pulls.length + 1, state: 'open', title: sent.title, html_url: `pull/${w.pulls.length + 1}` };
      w.pulls.push(pr);
      return answer(201, pr);
    }
    if ((m = /^PATCH \/pulls\/(\d+)$/.exec(route))) return (w.pulls[m[1] - 1].title = sent.title), answer(200, {});
    if (route === 'GET /actions/workflows/selfhost-pull.yml/runs') return answer(200, { total_count: w.runs[url.searchParams.get('head_sha')] ?? 0 });
    if (route === 'POST /actions/workflows/selfhost-pull.yml/dispatches') {
      w.dispatched.push([sent.ref, w.branch]);
      w.runs[w.branch] = 1;
      return new Response(null, { status: 204 });
    }
    throw new assert.AssertionError({ message: `the test's GitHub has no ${route}` });
  };

  w.env = {};
  w.run = async (args, published) => {
    w.log.length = 0;
    w.env.published = published;
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'selfhost-tag-'));
    fs.writeFileSync(path.join(root, COMPOSE), files[COMPOSE]);
    const code = await main(args.split(' '), {
      root,
      env: { GITHUB_REPOSITORY: IMAGE, GITHUB_TOKEN: 'made-up', PUBLISHED_TAG: published },
      now: () => NOW,
      sleep: async (ms) => { w.slept += ms; },
      log: (line) => w.log.push(line),
      fetch: async (u, init) => {
        const url = new URL(u);
        return url.host === 'ghcr.io' ? ghcr(url) : github(url, init);
      },
    });
    fs.rmSync(root, { recursive: true });
    w.said = w.log.join('\n');
    return code;
  };
  return w;
}

const cases = [];
const test = (name, run) => cases.push([name, run]);
const says = (w, ...parts) => parts.forEach((p) => assert.ok(w.said.includes(p), `expected '${p}' in:\n${w.said}`));

// ── check ────────────────────────────────────────────────────────────────────
test('check: the file names the newest complete release', async () => {
  const w = world();
  assert.equal(await w.run('check'), 0);
  says(w, 'current:', OLD);
});
test('check: it trails by less than 14 days', async () => {
  const w = world({ releases: { [OLD]: 60, 'v0.4.310': 13.5 } });
  assert.equal(await w.run('check'), 0);
  says(w, 'within the limit:', OLD, 'v0.4.310', '13.5 days');
});
test('check: it trails by more, and both tags and the age are named', async () => {
  const w = world({ releases: { [OLD]: 60, 'v0.4.310': 14.6 } });
  assert.equal(await w.run('check'), 1);
  says(w, '::error title=The self-host tag is too old::', OLD, 'v0.4.310', '14.6 days');
});
test('check: a release every few days does not hide an old one', async () => {
  const w = world({ releases: { [OLD]: 60, 'v0.4.310': 20, 'v0.4.311': 9, 'v0.4.312': 1 } });
  assert.equal(await w.run('check'), 1);
  says(w, 'v0.4.310', '20.0 days', 'the newest such release is v0.4.312');
});
test('check: the age counts from the last profile', async () => {
  const w = world({ releases: { [OLD]: 60, 'v0.4.310': { age: 30, late: { mesh: 3 } } } });
  assert.equal(await w.run('check'), 0);
  says(w, '3.0 days');
});
for (const without of ['full', ...PROFILES]) {
  test(`check: a newer tag without ${without} is ignored`, async () => {
    const w = world({ releases: { [OLD]: 60, 'v0.4.310': { age: 40, without: [without] } } });
    assert.equal(await w.run('check'), 0);
    says(w, `ignored: v0.4.310 has no image for ${without}`, 'current:');
  });
}
test('check: an older release is no finding, and tags compare as numbers', async () => {
  const w = world({ releases: { 'v0.4.99': 20, [OLD]: 60 } });
  assert.equal(await w.run('check'), 0);
  says(w, 'current:');
});
test('check: the second page of the list is read', async () => {
  const w = world({ pageOf: 3, releases: { [OLD]: 60, 'v0.4.310': 30 } });
  assert.equal(await w.run('check'), 1);
});
for (const [name, registry] of [
  ['refuses the connection', () => { throw new TypeError('fetch failed'); }],
  ['answers 503', () => answer(503, {})],
  ['answers 403', () => answer(403, {})],
  ['answers a page that is no JSON', () => new Response('<html>')],
  ['gives a list without one release', (url) => answer(200, url.pathname === '/token' ? { token: 'x' } : { tags: ['latest'] })],
]) {
  test(`check: the registry ${name}: not checked, which is neither a pass nor a finding`, async () => {
    const w = world({ registry });
    assert.equal(await w.run('check'), 2);
    says(w, 'NOT CHECKED', 'nothing about the tag');
    assert.ok(!w.said.includes('too old') && !w.said.includes('current'));
  });
}

// ── bump ─────────────────────────────────────────────────────────────────────
const newer = { [OLD]: 60, 'v0.4.310': 0 };
const changedLines = (before, after) => {
  const [a, b] = [before.split('\n'), after.split('\n')];
  assert.equal(a.length, b.length);
  return b.filter((line, i) => line !== a[i]);
};
test('bump: a completed release opens one pull request, two lines, and starts the pull check', async () => {
  const w = world({ releases: newer });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.equal(w.pulls.length, 1);
  assert.deepEqual(w.dispatched, [[BRANCH, 'commit1']]);
  assert.deepEqual(w.tree.tree.map((f) => f.path), [COMPOSE, GUIDE]);
  const changed = w.tree.tree.flatMap((f) => changedLines(at(real[f.path], OLD), f.content));
  assert.equal(changed.length, 2);
  assert.ok(changed.every((line) => line.includes(`${IMAGE}:v0.4.310`)));
});
test('bump: a second run for the same tag changes nothing', async () => {
  const w = world({ releases: newer });
  await w.run('bump', 'v0.4.310');
  w.writes.length = 0;
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.deepEqual(w.writes, []);
});
test('bump: a newer release updates the open pull request, on top of its own branch', async () => {
  const w = world({ releases: { ...newer, 'v0.4.311': 0 }, branchAt: 'v0.4.310', pulls: [{ number: 1, state: 'open', title: 'moves to v0.4.310', html_url: 'pull/1' }] });
  assert.equal(await w.run('bump', 'v0.4.311'), 0);
  assert.equal(w.pulls.length, 1);
  assert.match(w.pulls[0].title, /v0\.4\.311$/);
  assert.deepEqual(w.dispatched, [[BRANCH, 'commit1']]);
});
test('bump: that update keeps what a person changed on the branch', async () => {
  const w = world({ releases: { ...newer, 'v0.4.311': 0 }, branchAt: 'v0.4.310', pulls: [{ number: 1, state: 'open', title: 'moves to v0.4.310', html_url: 'pull/1' }] });
  assert.equal(await w.run('bump', 'v0.4.311'), 0);
  assert.equal(w.tree.base_tree, 'tree of before'); // every other file of the branch
  for (const f of w.tree.tree) assert.equal(f.content, BY_HAND + at(real[f.path], 'v0.4.311'));
});
test('bump: a tag whose pull request was closed gets no second one', async () => {
  const w = world({ releases: newer, pulls: [{ number: 1, state: 'closed', title: 'moves to v0.4.310', html_url: 'pull/1' }] });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.deepEqual(w.writes, []);
  says(w, 'already had one');
});
test('bump: an incomplete release moves nothing', async () => {
  const w = world({ releases: { [OLD]: 60, 'v0.4.310': { age: 0, without: ['mesh'] } } });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.deepEqual(w.writes, []);
});
test('bump: an older release published again moves nothing back', async () => {
  const w = world({ releases: { 'v0.4.299': 0, [OLD]: 60 } });
  assert.equal(await w.run('bump', 'v0.4.299'), 0);
  assert.deepEqual(w.writes, []);
});
test('bump: an open pull request for a newer release is not moved back', async () => {
  const w = world({ releases: newer, branchAt: 'v0.4.311', pulls: [{ number: 1, state: 'open', title: 'moves to v0.4.311', html_url: 'pull/1' }] });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.deepEqual(w.writes, []);
});
test('bump: the setting is off: one line with the click path, green, and the branch is checked', async () => {
  const w = world({ releases: newer, allowed: false });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.equal(w.log.filter((l) => l.startsWith('::')).length, 1);
  says(w, '::warning', 'Settings > Actions > General > Workflow permissions', `compare/master...${BRANCH}`);
  assert.deepEqual(w.dispatched, [[BRANCH, 'commit1']]);
});
test('bump: two runs at once leave one branch and one pull request', async () => {
  const w = world({ releases: newer });
  w.raced = true;
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  says(w, 'another run has just opened');
  assert.deepEqual(w.dispatched, [[BRANCH, 'other']]);
});
test('bump: a branch left over from an earlier release starts again from master', async () => {
  const w = world({ releases: newer, branchAt: 'v0.4.299' });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.deepEqual(w.commits.commit1.parents, ['base']);
  assert.equal(w.pulls.length, 1);
});
test('bump: a refusal to move such a branch says what a person does', async () => {
  const w = world({ releases: newer, branchAt: 'v0.4.299' });
  w.refuseForce = true;
  assert.equal(await w.run('bump', 'v0.4.310'), 1);
  says(w, 'Delete that branch and run this job again');
});
test('bump: with the setting still off, the prepared branch is kept', async () => {
  const w = world({ releases: newer, branchAt: 'v0.4.310', allowed: false });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.equal(w.branch, 'before');
  says(w, '::warning');
});
test('bump: the list lags behind the push, so it is read again', async () => {
  const w = world({ releases: newer, hidden: 2 });
  assert.equal(await w.run('bump', 'v0.4.310'), 0);
  assert.equal(w.slept, 20000);
  assert.equal(w.pulls.length, 1);
});
test('bump: a pull check that did not start is started by the next run', async () => {
  const w = world({ releases: newer, fail: 'POST /actions/workflows/selfhost-pull.yml/dispatches' });
  assert.equal(await w.run('bump', 'v0.4.310'), 1);
  says(w, 'The bump pull request failed');
  const again = world({ releases: newer, pulls: w.pulls, branchAt: 'v0.4.310' });
  assert.equal(await again.run('bump', 'v0.4.310'), 0);
  assert.equal(again.dispatched.length, 1);
  assert.equal(again.pulls.length, 1);
});
test('bump --dry-run writes nothing', async () => {
  const w = world({ releases: newer });
  assert.equal(await w.run('bump --dry-run'), 0);
  assert.deepEqual(w.writes, []);
  says(w, `would open a pull request that moves ${OLD} to v0.4.310`);
});

(async () => {
  let failed = 0;
  for (const [name, run] of cases) {
    try {
      await run();
      console.log(`ok    ${name}`);
    } catch (e) {
      failed++;
      console.log(`FAIL  ${name}\n${e.message}`);
    }
  }
  console.log(`${cases.length - failed} of ${cases.length} passed`);
  process.exitCode = failed ? 1 : 0;
})();
