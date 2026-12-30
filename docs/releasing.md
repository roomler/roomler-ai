# Cutting an agent release

An agent release is small and frequent: it is cut as soon as a green fix for a device is on
`master` and no other release is running. No date holds it, and it waits for no pull request:
what is late rides in the next one, hours later.

One script does it, whatever the version: [`scripts/release.cjs`](../scripts/release.cjs).

```bash
node scripts/release.cjs plan          # what would ride, and which gates hold; reads only
node scripts/release.cjs run --go      # the whole release, stopping at the first gate that does not hold
```

| Command | Does |
|---|---|
| `plan [--base <sha>]` | Lists the riders and reads every gate of the cut |
| `cut [--base <sha>] --go` | Writes the bump commit on the base, pushes `bump-<V>`, starts both rehearsals |
| `status` | Says where the round stands |
| `evidence update-full`, `update-short` or `update-machine`, `--sha256 <sum> --text "…"` | Records an update check, for the very package that was tested |
| `tag setup --go`, then `tag agent --go` | The wizard's tag, then the agent's and the bump PR |
| `verify` | Reads what was published: the assets, their sums and attestations, the updater's feed |
| `notes [--dir <folder>] --go` | Puts the words for people above the release's list of pull requests |

Without `--go`, `cut`, `tag` and `notes` check everything and write nothing. The round's state is one JSON
file a version in `~/.roomler-release` (`ROOMLER_RELEASE_STATE` names another folder). A session
that takes over a round needs that file.

- **To hold a release**, write a file `HOLD` into that folder, with the reason as its first line. No tag is
  pushed while it is there, and `run` waits for its end.
- **A cut that broke half way** goes on with the same `cut --go`: it takes the commit and the runs that are there.
  It stops if somebody else's release run or bump PR has come up meanwhile.
- **After the publication** the self-host images are dispatched for the new tag; the script does not do that.

## The order

```mermaid
sequenceDiagram
    participant P as Pull request
    participant M as master
    participant B as bump-V
    participant G as GitHub releases
    P->>P: CI, review, the field row on a test build
    P->>M: merge
    M->>B: cut, one bump commit on the base
    B->>B: both rehearsals build, sign and package
    P->>M: later merges go on, they ride in the next release
    B->>G: setup-v tag, the wizard is published and served
    B->>G: agent-v tag on the rehearsed commit, the agent is published
    B->>M: merge the bump PR
    G->>G: verify
```

**The tag goes on the rehearsed commit.** So a merge after the cut changes nothing in the release,
and `master` stays open. It closes only between the agent's tag and the merge of the bump PR,
because a second bump cannot start before the first is in.

**The wizard goes first**, so that no new install fetches an older wizard than the agent it installs.

## The gates

| Gate | Holds when | Why |
|---|---|---|
| CI of the base | `ci.yml` is green on the base, or on an older commit when only docs changed since; the newest `integration-tests.yml` and `installer-smoke.yml` runs that the base contains are green | The installer smoke installs and upgrades the real packages on Windows |
| Something to ship | A changed file is in a package | A change to the server or the page needs a [roll](deployment.md), not a release |
| Who releases | `gh` is logged in as the author of the last bump PR | The login is one for the whole computer, and a pull request in a public repository names it |
| Which script, which number | The script is `master`'s own, and the number is above every tag | An old copy judges by old lists |
| No second release | No bump PR is open, and no release or promote run is in flight | Two rounds would overwrite each other's build seed ([build-caches.md](build-caches.md)) |
| Both rehearsals | Green, on the candidate itself | They sign, notarise and install what the tag run publishes |
| **The update checks** | Each one that `plan` names is recorded, for a package that the rehearsal holds now | A device that cannot update cannot be repaired by the next release. A second attempt of a rehearsal signs again, so its packages need the check again |
| The build seed | No later run saved one | The tag run reuses the rehearsal's build |
| The vendored FFmpeg | Its assets are the ones of the cut | They are replaced in place, under one name |
| The served install scripts | They are the tag's, or `--scripts-differ "<why>"` says why not | The server ships them, not the release (`ship-it` skill §2) |

A gate that cannot be read counts as not holding, and so does a list of runs that comes back empty. What
rides is counted from the last release that was **published**: a tag that published nothing released nothing.

### The update check

It runs on the rehearsal's signed packages, on a Windows guest. The changed files decide how much of it
a release needs (`FULL_CHECK`, `MACHINE_CHECK` and `CANNOT_STOP_AN_UPDATE` in the script):

| A release that changes | Needs | Which is |
|---|---|---|
| What installs, replaces, starts or watches the daemon, decides whether a release is taken, or the wizard | `update-full` | A person installs the new package over the published version, and the published version takes it by its own updater. Each time exactly one daemon runs, of the new version, for five minutes and after a restart of Windows |
| The Windows service, the per-machine package, the updater, the watcher after an install, or held files | `update-machine` as well | The per-machine package, taken by the device's own updater and with a file of it held open. That road has an elevated start, the service's mode and repairs of its own. The other two checks are for the per-user package and say nothing about it, so the script refuses the sum of the wrong package |
| Any other file of a package, a new one too: the shared crates, vendored code, `Cargo.lock`, the toolchain | `update-short` | The published version takes the new one by its own updater, and one daemon of the new version runs for five minutes |
| Only other programs, tests, or what a session does that neither runs before the first connection nor counts as live work | none | The installer smoke in CI, which installs and upgrades the real packages |

- **All three** are commands of the lab's `vmtest/update-check.sh` in the deploy repository: `full`, `short` and
  `machine`. Each prints its `evidence` line, and its result is GREEN, RED, or NOT RUN when the check itself failed.
- **Each package has a guest of its own**, made by `make --from <published>`. Make both right after a publication:
  a check whose `--from` is no longer the published version is NOT RUN. The two run one after the other.
- **What a check speaks for:** the commit and its packaging, not the published bytes. The tag builds and signs the
  same commit once more, so the published files have other sums than the rehearsal's. `verify` reads those.
- **What a Windows guest cannot show:** the Linux and macOS packaging, the Mac's supervisor, and the wizard
  itself with the `install.sh` that it carries. The field row of the pull request stands for those, on the
  system that it changes.

## The notes

The release page lists the pull requests by itself. What changed for the people who use it stands above
that list, in plain words:

- `~/.roomler-release/notes/<pull request>.md` holds the words for one pull request, and `known.md` the
  known faults. `--dir` names another folder.
- Without a file, a `fix`, `feat` or `perf` that is in a package is named by its title.
- An empty file keeps a pull request out of the notes.

`notes --go` can run again: it replaces what it wrote before.

## What is no gate

- **A field row.** It belongs to the pull request and runs on a test build before the merge. That is
  where a red row costs one pull request instead of everybody's release.
- **A read after the publication.** Longer sessions, other systems and the fleet's own numbers are
  read afterwards. A red one is a fix in the next release.

⚠️ **There is no canary channel**: a published release reaches every device at its next check, within
about four hours. That is why the update check has no exception, and why a release stays small:
the fewer the riders, the sooner a fault has a name.
