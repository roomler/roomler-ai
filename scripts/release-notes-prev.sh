#!/usr/bin/env bash
#
# release-notes-prev.sh <tag> [<target-sha>]: the body of an agent release,
# GitHub's generated list of the pull requests merged since the PREVIOUS
# agent release (#4973). release-agent.yml's `release` job runs it into
# release-notes.md, which "Create release" publishes.
#
# WHY THIS EXISTS
#
#   `generate_release_notes: true` lists from the newest release tag on the
#   tagged commit's ancestry. Each agent-v* tag sits on its own bump commit
#   off master, so that tag stayed tunnel-v0.4.215, and every round's list
#   held every PR merged since:
#
#     agent-v0.4.246   124,211 characters with its notes, 789 under the limit
#     agent-v0.4.247   121,367 bytes for the list alone; the edit that put
#                      the notes above it was refused, HTTP 422 "body is too
#                      long (maximum is 125000 characters)"
#
#   Past the limit, softprops/action-gh-release cuts the body at 124,999
#   characters: the list loses its tail, its compare link with it, and no
#   notes fit above it any more.
#
# WHAT IT DOES
#
#   1. The previous release is the highest VERSION among the published
#      (non-draft) agent-v* releases below <tag>, read from the API, since a
#      shallow checkout has no tags. Never the newest by date; the prefix
#      keeps setup-v*, tunnel-v* and seed-cache out; a final release ranks
#      above every rc of its own MAJOR.MINOR.PATCH.
#   2. POST releases/generate-notes with tag_name and previous_tag_name. It
#      computes a body and creates nothing. <target-sha> goes as
#      target_commitish ONLY when <tag> does not exist yet (a dispatch whose
#      release will create it), never for a tag that exists (#2013, the
#      ship-it skill §6).
#   3. The body goes to stdout; the choice and the body's size to stderr.
#
#   It never fails a release. On any failure, or on a body over 100,000
#   characters (GitHub refuses a body over 125,000; the rest is room for the
#   notes the cutter puts above the list), it prints one line instead,
#   `**Full Changelog**: https://github.com/<repo>/compare/<previous>...<tag>`,
#   and a ::warning:: on stderr. It always exits 0.
#
# Env:
#   GITHUB_REPOSITORY           owner/repo (default roomler/roomler-ai)
#   GH_TOKEN                    as for gh; in the job, its token: contents:
#                               write covers the list and generate-notes
#   RELEASE_NOTES_PREVIOUS_TAG  this previous release instead of the search:
#                               a list made by hand, or, with a tag that does
#                               not exist, the failure path (HTTP 400)

tag=${1:-}
target=${2:-}
repo=${GITHUB_REPOSITORY:-roomler/roomler-ai}
max_chars=100000
prev=

log() { printf 'release-notes-prev: %s\n' "$*" >&2; }

# The one-line body, and why on stderr. Ends the script, with 0.
short_body() {
  printf '::warning::release notes: %s; the body is one link instead of the list\n' "$1" >&2
  if [ -n "$prev" ] && [ -n "$tag" ]; then
    printf '**Full Changelog**: https://github.com/%s/compare/%s...%s\n' "$repo" "$prev" "$tag"
  elif [ -n "$tag" ]; then
    printf '**Full Changelog**: https://github.com/%s/commits/%s\n' "$repo" "$tag"
  else
    printf '**Full Changelog**: https://github.com/%s/releases\n' "$repo"
  fi
  exit 0
}

# gh api, bounded, so that a call that hangs cannot hold the release job.
gh_api() {
  if command -v timeout >/dev/null 2>&1; then timeout 120 gh api "$@"; else gh api "$@"; fi
}

# gh_api with three tries, 5 s apart: a 5xx or a dropped connection is
# usually gone at the next try. gh's own error lines pass through to stderr.
gh_api_retry() {
  local out try
  for try in 1 2 3; do
    if out=$(gh_api "$@"); then
      printf '%s\n' "$out"
      return 0
    fi
    [ "$try" = 3 ] || sleep 5
  done
  return 1
}

[[ $tag =~ ^agent-v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]] \
  || short_body "'$tag' is not an agent-v<MAJOR>.<MINOR>.<PATCH>[-rc.<N>] tag"
command -v gh >/dev/null 2>&1 || short_body "gh is not on PATH"

# 1. The previous release.
if [ -n "${RELEASE_NOTES_PREVIOUS_TAG:-}" ]; then
  prev=$RELEASE_NOTES_PREVIOUS_TAG
  log "previous release: $prev (RELEASE_NOTES_PREVIOUS_TAG)"
else
  names=$(gh_api_retry --paginate "repos/$repo/releases?per_page=100" \
    --jq '.[] | select(.draft == false) | .tag_name') \
    || short_body "listing the releases of $repo failed"
  # One line out: the previous tag, a tab, how many agent-v* releases were read.
  # The key pads each number to nine digits, so that the keys sort as strings.
  pick=$(printf '%s\n' "$names" | LC_ALL=C awk -v tag="$tag" '
    function key(t,   v, rc, fin, a) {
      if (substr(t, 1, 7) != "agent-v") return ""
      v = substr(t, 8); rc = 0; fin = 1
      if (match(v, /-rc\.[0-9]+$/)) { rc = substr(v, RSTART + 4); v = substr(v, 1, RSTART - 1); fin = 0 }
      if (v !~ /^[0-9]+\.[0-9]+\.[0-9]+$/) return ""
      split(v, a, ".")
      return sprintf("%09d.%09d.%09d.%d.%09d", a[1], a[2], a[3], fin, rc)
    }
    BEGIN { want = key(tag); best = ""; name = ""; n = 0 }
    { k = key($0); if (k == "") next; n++; if (k < want && k > best) { best = k; name = $0 } }
    END { printf "%s\t%d\n", name, n }')
  prev=${pick%%$'\t'*}
  n=${pick##*$'\t'}
  [ -n "$prev" ] || short_body "none of the ${n:-0} published agent-v* releases is below $tag"
  log "previous release: $prev (the highest version below $tag among $n published agent-v* releases)"
fi

# 2. Does <tag> exist? The exact-match ref endpoint: an answer that names the
#    tag is yes, HTTP 404 is no, and anything else is unknown, which sends no
#    target_commitish either.
ref=$(gh_api "repos/$repo/git/ref/tags/$tag" --jq .ref 2>&1)
case $ref in
  "refs/tags/$tag") exists=yes ;;
  *"HTTP 404"*) exists=no ;;
  *) exists=unknown ;;
esac
args=(-X POST "repos/$repo/releases/generate-notes" -f "tag_name=$tag" -f "previous_tag_name=$prev")
if [ "$exists" = no ] && [ -n "$target" ]; then
  args+=(-f "target_commitish=$target")
  log "$tag does not exist yet: the list ends at target_commitish $target"
elif [ "$exists" = no ]; then
  log "$tag does not exist yet, and no <target-sha> was given: GitHub ends the list at the default branch"
elif [ "$exists" = yes ]; then
  log "$tag exists: no target_commitish is sent (#2013)"
else
  log "could not tell whether $tag exists (${ref##*$'\n'}): no target_commitish is sent"
fi

# 3. The list.
body=$(gh_api_retry "${args[@]}" --jq .body) \
  || short_body "generate-notes for $prev...$tag failed"
[ -n "$body" ] || short_body "generate-notes for $prev...$tag returned an empty body"
chars=$(printf '%s' "$body" | LC_ALL=C.UTF-8 wc -m | tr -dc 0-9)
prs=$(printf '%s\n' "$body" | awk '/^## /{ inl = /^## What/; next } inl && /^\* /{ n++ } END{ print n + 0 }')
log "body: ${chars:-?} characters, $prs pull requests"
if [ -z "$chars" ] || [ "$chars" -gt "$max_chars" ]; then
  short_body "the list for $prev...$tag is ${chars:-an unknown number of} characters, over $max_chars"
fi
printf '%s\n' "$body"
exit 0
