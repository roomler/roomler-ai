#!/usr/bin/env node
// #3401: the self-host compose file's Roomler tag follows the releases.
//
//   node scripts/selfhost-tag.cjs check            is the tag this checkout names too old?
//   node scripts/selfhost-tag.cjs bump             open, or update, the pull request that moves it
//   node scripts/selfhost-tag.cjs bump --dry-run   say what `bump` would do, and write nothing
//
// A release counts when the registry holds its image for all five profiles: `<tag>` for
// `full` and `<tag>-<profile>` for the other four. A tag with one missing is ignored.
//
// `check` reads the registry without a login. It exits with
//   0  the tag is current, or every newer complete release is at most GAP_DAYS old;
//   1  a newer complete release has been out for longer than that;
//   2  NOT CHECKED: the registry gave no usable answer. Neither a pass nor a finding.
// A release's age counts from the day its last profile was built. The registry keeps no
// publication time that a reader without a login can see; the two are minutes apart.
//
// `bump` runs at the end of publish-selfhost-image.yml, which sets its environment. It never
// merges, never moves the tag backwards, and opens no second pull request for a tag that
// has had one. docs/self-hosting.md, "How the Roomler tag moves", says what a person does.
//
// scripts/selfhost-tag-test.cjs runs both commands against a made-up registry and GitHub.
'use strict';
const fs = require('node:fs');
const path = require('node:path');

const COMPOSE = 'docker-compose.selfhost.yml';
const GUIDE = 'docs/self-hosting.md';
const PROFILES = ['collab', 'remote', 'mesh', 'access']; // `full` is the bare tag
const GAP_DAYS = 14;
const DAY = 24 * 60 * 60 * 1000;
const BRANCH = 'ci/selfhost-image-bump';
const PULL_CHECK = 'selfhost-pull.yml';
const RELEASE = /^v\d+\.\d+\.\d+$/;
const SETTING = 'Settings > Actions > General > Workflow permissions > "Allow GitHub Actions to create and approve pull requests"';

class NotChecked extends Error {}

function compareTags(a, b) {
  const [x, y] = [a, b].map((t) => t.slice(1).split('.').map(Number));
  return x[0] - y[0] || x[1] - y[1] || x[2] - y[2];
}

// ── the two lines ────────────────────────────────────────────────────────────
const COMPOSE_LINE = /^([ \t]*image: \$\{ROOMLER_IMAGE:-ghcr\.io\/([a-z0-9._/-]+):)([^}\s]+)(\})/gm;
const GUIDE_LINE = /^(\| `roomler` \| `ghcr\.io\/([a-z0-9._/-]+):)([^`\s]+)(` \|)/gm;

function readPin(text, line, file) {
  const found = [...text.matchAll(line)];
  if (found.length !== 1) throw new Error(`${file} has ${found.length} lines that name the Roomler image, expected 1`);
  const [, , image, tag] = found[0];
  if (!RELEASE.test(tag)) throw new Error(`${file} names the tag '${tag}', which is not v<major>.<minor>.<patch>`);
  return { image, tag };
}

function movePin(text, line, file, tag) {
  readPin(text, line, file);
  return text.replace(line, (_, before, _image, _old, after) => before + tag + after);
}

// ── the registry, without a login ────────────────────────────────────────────
function registry(image, { fetch, sleep }) {
  let token;
  async function get(url, headers) {
    let why;
    for (const pause of [5000, 20000, 0]) {
      try {
        const res = await fetch(url, { headers, signal: AbortSignal.timeout(30000) });
        if (res.ok) return { body: await res.json(), link: res.headers.get('link') };
        why = `HTTP ${res.status}`;
      } catch (e) {
        why = e.name === 'TimeoutError' ? 'no answer in 30 s' : 'no usable answer';
      }
      if (pause) await sleep(pause);
    }
    throw new NotChecked(`ghcr.io, asked for ${new URL(url).pathname}: ${why}, three times`);
  }
  const base = `https://ghcr.io/v2/${image}`;
  const read = async (url, accept) => {
    token ??= (await get(`https://ghcr.io/token?service=ghcr.io&scope=repository:${image}:pull`, {})).body?.token;
    if (!token) throw new NotChecked('ghcr.io gave no pull token');
    return get(url, { Authorization: `Bearer ${token}`, ...(accept && { Accept: accept }) });
  };
  const manifest = async (ref) =>
    (await read(`${base}/manifests/${ref}`, [
      'application/vnd.oci.image.index.v1+json',
      'application/vnd.oci.image.manifest.v1+json',
      'application/vnd.docker.distribution.manifest.list.v2+json',
      'application/vnd.docker.distribution.manifest.v2+json',
    ].join(', '))).body;

  return {
    async tags() {
      const tags = [];
      for (let url = `${base}/tags/list?n=1000`; url; ) {
        const { body, link } = await read(url);
        if (!Array.isArray(body.tags)) throw new NotChecked('ghcr.io answered with no list of tags');
        tags.push(...body.tags);
        const next = /<([^>]+)>;\s*rel="?next"?/.exec(link ?? '');
        url = next && new URL(next[1], url).href;
      }
      return tags;
    },
    async builtAt(tag) {
      let m = await manifest(tag);
      if (m.manifests) {
        const one = m.manifests.find((p) => p.platform?.os === 'linux');
        if (!one) throw new NotChecked(`ghcr.io lists no linux image under ${tag}`);
        m = await manifest(one.digest);
      }
      if (!m.config?.digest) throw new NotChecked(`ghcr.io names no image configuration for ${tag}`);
      const at = Date.parse((await read(`${base}/blobs/${m.config.digest}`)).body.created);
      if (Number.isNaN(at)) throw new NotChecked(`the image ${tag} carries no build date`);
      return at;
    },
  };
}

// The complete releases, oldest first, and what each incomplete one lacks.
function sortReleases(tags) {
  const has = new Set(tags);
  const names = new Set(tags.map((t) => t.replace(/-(collab|remote|mesh|access)$/, '')).filter((t) => RELEASE.test(t)));
  const complete = [];
  const incomplete = [];
  for (const tag of [...names].sort(compareTags)) {
    const missing = PROFILES.filter((p) => !has.has(`${tag}-${p}`));
    if (!has.has(tag)) missing.unshift('full');
    if (missing.length) incomplete.push({ tag, missing });
    else complete.push(tag);
  }
  // The file names a published release, so an empty answer is not the whole list.
  if (!complete.length) throw new NotChecked('the list ghcr.io gave holds no release with all five profiles');
  return { complete, incomplete };
}

const allProfiles = (tag) => [tag, ...PROFILES.map((p) => `${tag}-${p}`)];

function sayIgnored(incomplete, pinned, log) {
  for (const { tag, missing } of incomplete) {
    if (compareTags(tag, pinned) > 0) log(`ignored: ${tag} has no image for ${missing.join(', ')}`);
  }
}

// ── check ────────────────────────────────────────────────────────────────────
async function check(io) {
  const { image, tag: pinned } = readPin(fs.readFileSync(path.join(io.root, COMPOSE), 'utf8'), COMPOSE_LINE, COMPOSE);
  const ghcr = registry(image, io);
  const { complete, incomplete } = sortReleases(await ghcr.tags());
  sayIgnored(incomplete, pinned, io.log);
  const newer = complete.filter((t) => compareTags(t, pinned) > 0);
  if (!newer.length) {
    io.log(`current: ${COMPOSE} names ${pinned}, and no newer release has all five profiles`);
    return 0;
  }
  // The oldest one decides: with a release every few days, the newest is never old.
  let oldest;
  for (const tag of newer) {
    const at = Math.max(...(await Promise.all(allProfiles(tag).map(ghcr.builtAt))));
    if (!oldest || at < oldest.at) oldest = { tag, at };
  }
  const age = (io.now() - oldest.at) / DAY;
  const newest = newer.at(-1);
  const facts = `${COMPOSE} names ${pinned}, and ${oldest.tag} has been out for all five profiles for ${age.toFixed(1)} days (the limit is ${GAP_DAYS})`
    + (newest === oldest.tag ? '' : `; the newest such release is ${newest}`);
  if (age <= GAP_DAYS) {
    io.log(`within the limit: ${facts}`);
    return 0;
  }
  io.log(`::error title=The self-host tag is too old::${facts}. Merge the pull request from the branch ${BRANCH}, or move the tag by hand: ${GUIDE}, "How the Roomler tag moves".`);
  return 1;
}

// ── bump ─────────────────────────────────────────────────────────────────────
function github({ fetch, env }) {
  const { GITHUB_REPOSITORY: repo, GITHUB_TOKEN: token } = env;
  if (!repo || !token) throw new Error('bump needs GITHUB_REPOSITORY and GITHUB_TOKEN');
  const call = async (method, route, body) => {
    const res = await fetch(`${env.GITHUB_API_URL || 'https://api.github.com'}/repos/${repo}${route}`, {
      method,
      headers: { Authorization: `Bearer ${token}`, Accept: 'application/vnd.github+json', 'X-GitHub-Api-Version': '2022-11-28' },
      body: body && JSON.stringify(body),
      signal: AbortSignal.timeout(30000),
    });
    const text = await res.text();
    return { status: res.status, ok: res.ok, body: text ? JSON.parse(text) : null };
  };
  const must = async (method, route, body) => {
    const res = await call(method, route, body);
    if (!res.ok) throw new Error(`GitHub answered ${res.status} to ${method} ${route}: ${res.body?.message}`);
    return res.body;
  };
  return { repo, call, must };
}

const prTitle = (tag) => `chore(selfhost): the compose file follows ${tag}`;

function prBody(from, to) {
  return `\`${COMPOSE}\` moves from \`${from}\` to \`${to}\`, and so does its row in \`${GUIDE}\`. The registry holds \`${to}\` for all five profiles.

**Before you merge:** the run of \`Self-host pull\` on this pull request's head must be green on amd64 and arm64. The publishing flow started it; the workflows that usually start by themselves do not run on a pull request a workflow opened. If it is missing:

\`\`\`bash
gh workflow run ${PULL_CHECK} --ref ${BRANCH}
\`\`\`

A person merges this, never the flow. When a newer release is published for all five profiles, the flow adds a commit here that moves the tag on to it. If you close this without merging, the flow opens no other pull request for \`${to}\`.

Refs #3401
`;
}

async function bump(io, dryRun) {
  const gh = github(io);
  const base = (await gh.must('GET', '')).default_branch;
  const head = (await gh.must('GET', `/git/ref/heads/${base}`)).object.sha;
  const file = async (name, ref) =>
    Buffer.from((await gh.must('GET', `/contents/${name}?ref=${ref}`)).content, 'base64').toString('utf8');
  const compose = await file(COMPOSE, head);
  const { image, tag: pinned } = readPin(compose, COMPOSE_LINE, COMPOSE);

  // Right after a push the list can lack the new tag, so it is asked for by name.
  const { PUBLISHED_TAG: tag, PUBLISHED_PROFILE: profile } = io.env;
  const published = tag && (profile && profile !== 'full' ? `${tag}-${profile}` : tag);
  let tags = await registry(image, io).tags();
  for (let i = 0; published && !tags.includes(published); i++) {
    if (i === 6) throw new NotChecked(`the tag this run published, ${published}, is not in the list ghcr.io gives`);
    await io.sleep(10000);
    tags = await registry(image, io).tags();
  }
  const { complete, incomplete } = sortReleases(tags);
  sayIgnored(incomplete, pinned, io.log);
  const target = complete.at(-1);
  if (compareTags(target, pinned) <= 0) {
    io.log(`nothing to move: ${base} names ${pinned}, and no newer release has all five profiles`);
    return 0;
  }

  const owner = gh.repo.split('/')[0];
  const pulls = await gh.must('GET', `/pulls?state=all&base=${base}&head=${owner}:${BRANCH}&per_page=100`);
  const open = pulls.find((pr) => pr.state === 'open');
  const past = pulls.find((pr) => pr.state !== 'open' && pr.title.split(/\s+/).includes(target));
  if (past) {
    io.log(`::notice title=No bump pull request::${target} already had one, and it is closed: ${past.html_url}`);
    return 0;
  }
  const found = await gh.call('GET', `/git/ref/heads/${BRANCH}`);
  if (!found.ok && found.status !== 404) throw new Error(`GitHub answered ${found.status} when asked for the branch ${BRANCH}`);
  const branch = found.ok ? found.body.object.sha : null;
  const onBranch = branch && readPin(await file(COMPOSE, branch), COMPOSE_LINE, `${COMPOSE} on ${BRANCH}`).tag;
  if (open && compareTags(onBranch, target) > 0) {
    io.log(`nothing to move: ${open.html_url} already names ${onBranch}, newer than ${target}`);
    return 0;
  }
  if (dryRun) {
    const would = !open ? 'would open a pull request that moves' : onBranch === target ? `${open.html_url} already moves` : `would update ${open.html_url} to move`;
    io.log(`dry run: ${would} ${pinned} to ${target}`);
    return 0;
  }

  const text = { title: prTitle(target), body: prBody(pinned, target) };
  let at = branch;
  if (onBranch !== target) {
    // An open pull request gets a commit on top of its own branch, made from that branch's
    // files, so a person's commits there stay. Moving the branch to the default branch's head
    // could also carry changes to workflow files, which a workflow's token may not write.
    const from = open ? branch : head;
    const tree = await gh.must('POST', '/git/trees', {
      base_tree: (await gh.must('GET', `/git/commits/${from}`)).tree.sha,
      tree: [
        { path: COMPOSE, mode: '100644', type: 'blob', content: movePin(await file(COMPOSE, from), COMPOSE_LINE, COMPOSE, target) },
        { path: GUIDE, mode: '100644', type: 'blob', content: movePin(await file(GUIDE, from), GUIDE_LINE, GUIDE, target) },
      ],
    });
    at = (await gh.must('POST', '/git/commits', { message: `${text.title}\n\nRefs #3401`, tree: tree.sha, parents: [from] })).sha;
    if (open) await gh.must('PATCH', `/git/refs/heads/${BRANCH}`, { sha: at });
    else if (branch) {
      // Left over from an earlier release, with no pull request on it.
      const moved = await gh.call('PATCH', `/git/refs/heads/${BRANCH}`, { sha: at, force: true });
      if (!moved.ok) throw new Error(`GitHub refused to move the old branch ${BRANCH} (${moved.status}: ${moved.body?.message}). Delete that branch and run this job again`);
    } else {
      const made = await gh.call('POST', '/git/refs', { ref: `refs/heads/${BRANCH}`, sha: at });
      // The five profiles publish side by side, so another run can have made it first.
      if (made.status === 422 && /already exists/i.test(JSON.stringify(made.body))) at = (await gh.must('GET', `/git/ref/heads/${BRANCH}`)).object.sha;
      else if (!made.ok) throw new Error(`GitHub answered ${made.status} when asked to make the branch ${BRANCH}: ${made.body?.message}`);
    }
  }

  if (!open) {
    const made = await gh.call('POST', '/pulls', { ...text, head: BRANCH, base });
    const why = JSON.stringify(made.body);
    if (made.ok) io.log(`opened ${made.body.html_url}: it moves ${pinned} to ${target}`);
    else if (made.status === 403 && /not permitted to create/i.test(why))
      io.log(`::warning title=The bump pull request was not opened::This repository does not let a workflow open a pull request. The change to ${target} is ready on the branch ${BRANCH}: open it at https://github.com/${gh.repo}/compare/${base}...${BRANCH}?expand=1, and to have the next one opened for you switch on ${SETTING}.`);
    else if (made.status === 422 && /already exists/i.test(why)) io.log('another run has just opened the pull request');
    else throw new Error(`GitHub answered ${made.status} when asked to open the pull request: ${made.body?.message}`);
  } else if (onBranch !== target || !open.title.includes(target)) {
    await gh.must('PATCH', `/pulls/${open.number}`, text);
    io.log(`updated ${open.html_url}: it now moves ${pinned} to ${target}`);
  } else io.log(`${open.html_url} already moves ${pinned} to ${target}`);

  // A pull request opened with the workflow's own token starts no other workflow.
  const runs = await gh.must('GET', `/actions/workflows/${PULL_CHECK}/runs?head_sha=${at}&per_page=1`);
  if (runs.total_count) io.log(`the pull check already ran, or is running, on ${at}`);
  else {
    await gh.must('POST', `/actions/workflows/${PULL_CHECK}/dispatches`, { ref: BRANCH });
    io.log(`started the pull check on ${at}`);
  }
  return 0;
}

async function main(argv, overrides = {}) {
  const io = {
    root: process.cwd(),
    env: process.env,
    fetch: globalThis.fetch,
    now: Date.now,
    sleep: (ms) => new Promise((done) => setTimeout(done, ms)),
    log: console.log,
    ...overrides,
  };
  const [command, ...rest] = argv;
  const dryRun = rest.length === 1 && rest[0] === '--dry-run';
  if (!(command === 'check' && !rest.length) && !(command === 'bump' && (!rest.length || dryRun))) {
    io.log('usage: selfhost-tag.cjs check | bump [--dry-run]');
    return 64;
  }
  try {
    return command === 'check' ? await check(io) : await bump(io, dryRun);
  } catch (e) {
    const next = command === 'check'
      ? 'This says nothing about the tag, good or bad: run the check again.'
      : 'The image is published all the same: run this job again.';
    if (e instanceof NotChecked) {
      io.log(`::error title=NOT CHECKED, the registry did not answer::${e.message}. ${next}`);
      return 2;
    }
    io.log(`::error title=${command === 'check' ? 'The self-host tag cannot be read' : 'The bump pull request failed'}::${String(e.message).replace(/\s+/g, ' ')}`);
    return 1;
  }
}

module.exports = { main, COMPOSE, GUIDE, BRANCH, PROFILES };

if (require.main === module) main(process.argv.slice(2)).then((code) => { process.exitCode = code; });
