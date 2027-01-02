# Code signing

How every published Roomler artifact gets signed, why the pipeline is shaped
the way it is, and the exact sequence to (re)establish the credentials.

Publisher of record: **G ROX LTD** (Plovdivska 110, 4400 Pazardzhik, Bulgaria
— UIC/EIK `205174895`, VAT `BG205174895`). The Windows "Verified publisher"
string, the MSI `Manufacturer`, the `.deb` maintainer and the EXE
`CompanyName` all carry this name; if any of them drifts, sweep them back
together (see [Identity alignment](#identity-alignment)). ⚠️ The one exception
is the **macOS Developer ID team name, `G ROX EOOD`** — the same company under
its Bulgarian legal form, and not something a sweep can change (§9).

---

## 1. The two facts that shaped the design

**A PFX-based public code-signing certificate can no longer be bought.**
Since June 2023 the CA/Browser Forum requires every publicly-trusted
code-signing private key to live in FIPS 140-2 Level 2 hardware. The
`WIN_CODESIGN_PFX_BASE64` secret the workflows historically gated on was a
secret that could never be filled — which is why every release up to and
including `agent-v0.3.0-rc.361` shipped `-unsigned`. Signing therefore runs
against a cloud HSM.

**Signing does not clear SmartScreen on day one.** Microsoft removed
instant-reputation-for-EV in 2024; OV, EV and Azure Artifact Signing all build
SmartScreen reputation organically from download volume. What signing buys
*immediately*:

| Outcome | Effect |
|---|---|
| UAC shows **Verified publisher: G ROX LTD** instead of "Unknown publisher" | immediate |
| AppLocker / WDAC **publisher** rules become possible (IT allow-lists the publisher once, not per-release hashes) | immediate — the big corporate-deployment win |
| ESET / Defender heuristic false positives drop (the rc.28 "downloader trojan" quarantine class) | immediate-ish |
| macOS Gatekeeper accepts the `.pkg` / wizard | immediate |
| SmartScreen prompt disappears | accrues with downloads — but now accrues *per publisher across releases* instead of restarting from zero every release |

## 2. Provider: Azure Artifact Signing (formerly "Trusted Signing")

- ~$10/month Basic tier (5 000 signatures/month; a full agent release signs
  ~7 files).
- Certificates chain to the **Microsoft Identity Verification Root CA 2020**
  (in the Windows root program back to Win7 SP1 with automatic root updates).
- Leaf certificates auto-rotate on a ~3-day lifetime — which is why **RFC3161
  timestamping is mandatory**, and why the CI verify step hard-fails on a
  signature with no countersignature. A timestamped signature stays valid
  after the leaf expires; an untimestamped one dies in days.
- **Zero key material exists in GitHub.** CI authenticates with GitHub OIDC
  (`azure/login` + a federated credential on an Entra app registration); the
  key never leaves Microsoft's HSM. The six `AZURE_*` values in repo
  configuration are **variables**, not secrets — none are confidential.
- EU **organizations** are eligible (G ROX LTD is Bulgarian — qualifies).
  EU *individuals* are not (US/Canada only), which is why signing runs under
  the company identity.

## 2b. Live status — all three platforms sign (Azure 2026-08-22, Apple 2026-09-08)

- Identity validation **Completed** for G ROX LTD (id
  `2390bcea-a3d5-4919-a624-cb209c875bf7`, valid to 2028-11-21).
- Account `roomlersigning` (Basic) in **polandcentral**; profile
  `roomler-public-trust`; subscription `cb6a5135-9bee-4a35-890f-a3f38f867e88`
  under goran.jovanov@roomler.live.
- Field-proven: a roomler binary signed from the dev box verifies with
  `signtool verify /pa` as `CN=G ROX LTD, O=G ROX LTD, L=Pazardzhik, C=BG`.
- GitHub OIDC wired: app `roomler-ai-github-signing`
  (`9a452e59-1312-49d8-bc4a-8f443be19c5f`), signer role scoped to the
  profile, all seven repo variables set.
- **Federated-credential caveat**: this tenant rejects wildcard
  (`refs/tags/*`) subjects — Graph's GitHub-issuer rules refused the
  flexible expression. The working credentials are exact-subject
  `ref:refs/heads/master` (dispatch rehearsals) and
  **`environment:release`** — which is why every job that calls
  `sign-windows` in azure mode carries `environment: release`. Removing
  that line breaks the OIDC exchange for tag builds.
- **GPG is LIVE** (re-checked 2026-08-24 — this line previously said "pending"
  and was stale). `agent-v0.3.0-rc.458` publishes 9 `.asc` sidecars plus
  `roomler-release-pubkey.asc`: ed25519 primary `[C]` certify-only
  `D654B016256FD92A81634A0E2AD1E9F025973A7F` + ed25519 `[S]` subkey
  `5DB8221F546288DE780C10D3A2C53E5FE6FA485A`, both to 2028-08-22. Signatures
  verify; a flipped byte gives `BAD signature`. **The agent checks them too**
  (this line said "does not check them yet" long after that stopped being
  true): a `.deb`/`.pkg` update is refused unless its `.asc` verifies against
  the signing subkey pinned in the binary — see §7b.
- **Apple is LIVE and field-verified** (2026-09-08; this line said "still
  pending" for two weeks after that and was stale — FR-7, #778). Enrolment
  `5XS5WN8R99` completed for **G ROX EOOD**, team `4TG7586MY5` — the same
  company as G ROX LTD, under the name its D-U-N-S record holds (§9). Developer ID
  **Application** and **Installer** certificates are issued on the **G2**
  Sub-CA, valid to 2031-09-09; the notarytool key is an App Store Connect team
  key. `60-apple-setup.sh` produced the six `APPLE_*` secrets.
- The first run with real credentials was refused: notarisation returned
  `Invalid` for a self-signed bundle inside a signed `.pkg` (#1521, fixed).
  Nothing before real credentials could have exercised that path.
- ⚠️ **The entitlements never shipped until FR-97 P2f.** The lane signed
  `roomlerd` with `--entitlements`, then signed `roomlerd.app` without them,
  and signing a bundle re-signs its main executable. Nobody noticed while
  every key in `packaging/macos/entitlements.plist` was `false`. P2f's
  candidate found it: a Developer-ID, hardened-runtime `roomlerd` with no
  `device.audio-input`, the one entitlement a recording's microphone needs.
  The bundle signature now carries them, and the lane asserts the key on the
  final binary.
- Field proof, on a real Mac, of the **published** `.pkg` with quarantine set —
  the path an end user's download actually takes:
  `spctl -a -vvv -t install` → `source=Notarized Developer ID`,
  `origin=Developer ID Installer: G ROX EOOD (4TG7586MY5)`
  ([result](https://github.com/gjovanov/roomler-ai/issues/778#issuecomment-5589571740),
  [on the published artifact](https://github.com/gjovanov/roomler-ai/issues/778#issuecomment-5589756486)).
  That line is the only check that tells *signed* from *signed AND notarised*.
- ⚠️ What a *release* carries and what the *machine installing an update*
  checks are different questions — §7b. The agent's own check of a `.pkg`
  update is the GPG `.asc` against its pinned key, not the Apple signature, and
  since FR-97 P6a the version inside the `.pkg` must be the release it was
  offered as.

## 3. Credential setup — `scripts/signing/`

Idempotent operator scripts, in order. State (public identifiers only) is
shared through `scripts/signing/.roomler-signing.json` so each value is typed
once. Full per-script docs in `scripts/signing/README.md`.

```text
00-preflight.ps1              tooling, subscription, region, billing type, country
10-azure-provision.ps1        Artifact Signing account + operator roles
                              -> then submit identity validation IN THE PORTAL
                                 (portal-only; 1 to 20 business days; the script
                                 prints a filled-in field sheet for G ROX LTD)
15-azure-identity-status.ps1  status guide; -SetId <guid> records the portal result
                              (validation status is PORTAL-ONLY -- no ARM/CLI surface)
20-azure-cert-profile.ps1     PublicTrust certificate profile
30-github-oidc.ps1            app registration + federated credentials
                              + "Artifact Signing Certificate Profile Signer"
                              scoped to the PROFILE + the six repo variables
40-smoke-sign.ps1             sign a throwaway PE from the dev box (proves
                              profile + RBAC before any CI run)
```

Repository variables written by `30-github-oidc.ps1`:

```text
AZURE_SIGNING_ENDPOINT        https://plc.codesigning.azure.net (polandcentral —
                              westeurope refused new-subscription resources)
AZURE_SIGNING_ACCOUNT         Artifact Signing account name
AZURE_SIGNING_PROFILE         certificate profile name
AZURE_CLIENT_ID               app registration (federated, secret-less)
AZURE_TENANT_ID               Entra tenant
AZURE_SUBSCRIPTION_ID         subscription
AZURE_SIGNING_EXPECT_SUBJECT  expected CN — locks the publisher; a profile swap
                              that changes the subject fails CI verification
```

Apple (`60-apple-setup.sh csr|p12|secrets|check`): Developer ID Application +
Installer certs and the notarytool API key → six `APPLE_*` secrets. Org
enrolment needs a **D-U-N-S number** for G ROX LTD (free, ~1–2 weeks — start
it the same day as Azure identity validation; both run in parallel with all CI
work). GPG (`70-gpg-release-key.sh create|export`): ed25519 signing subkey →
`GPG_PRIVATE_KEY` / `GPG_PASSPHRASE` / `GPG_KEY_ID`; the primary key stays
offline.

## 4. What gets signed, where

```mermaid
graph LR
    TAG["a release tag<br/>agent-v* · setup-v* · tunnel-v*"]

    subgraph WIN["Windows — sign-windows · Azure Artifact Signing over OIDC"]
        W1["the payload first<br/>roomlerd.exe · roomler.exe"]
        W2["wintun.dll staged<br/>NEVER re-signed —<br/>WireGuard LLC's signature survives"]
        W3["then the MSIs<br/>harvested, then signed"]
        W1 -->|"no cargo build after this —<br/>a relink strips the signature"| W2 --> W3
    end

    subgraph MAC["macOS — Developer ID · team 4TG7586MY5"]
        M1["codesign<br/>+ productbuild for the .pkg"] --> M2["notarytool"]
        M2 --> M3["staple<br/>.pkg · Setup.app<br/>a loose binary cannot be stapled"]
        M3 --> M4["verify<br/>stapler validate · spctl"]
    end

    TAG --> W1
    TAG --> M1
    W3 --> PUB
    M4 --> PUB
    PUB["publish jobs<br/>+ GPG .asc per asset<br/>+ SLSA provenance attestation"] --> REL["GitHub release"]

    REL --> HUMAN["§7 — a person verifying<br/>Get-AuthenticodeSignature · spctl → Notarized Developer ID<br/>gh attestation verify · gpg --verify"]
    REL --> AGENT["§7b — the agent, before an update<br/>.msi → Authenticode publisher + embedded version<br/>.pkg · .deb · tarball → .asc vs the pinned key + embedded version"]
```

The diagram is the chain; the table is every artifact on it. The setup,
desktop and tunnel executables go through the same `sign-windows` step as the
MSI payload. At the right edge, every update is authenticated by the machine
installing it, and is also bound to the release it claims to be: the Windows
**MSI** from the start, the `.deb`, `.pkg` and tarball since FR-97 P6a (§7b).

| Artifact | Workflow | Mechanism |
|---|---|---|
| `roomlerd.exe`, `roomler.exe` **inside** both MSIs | release-agent | sign-windows, *before* `cargo wix` harvests |
| `roomler_msi_ca.dll` in the Binary table of both MSIs (#3375, the perUser one since #5494: msiexec extracts and loads it on every upgrade) | release-agent | sign-windows with the payload; the lane then reads it out of the built MSI and asserts the payload's signer and its imports (`.github/workflows/release-agent.yml:2203`) |
| perUser + perMachine `.msi` | release-agent | sign-windows, before the size-budget/sha256 steps |
| `roomler-desktop-<v>….exe` | release-agent | sign-windows |
| `roomlerd-<v>-aarch64-apple-darwin.pkg` | release-agent | inline codesign → productbuild → notarytool → staple → **verify** |
| `roomler-setup.exe`: its own asset `roomler-setup-<v>-x86_64-pc-windows-msvc.exe` (what `/api/setup/windows` serves, FR-129 C2) and the same file in the zip | release-setup | sign-windows, before zipping and staging; the staged EXE is checked byte for byte against the zip's, and `90-verify-release.ps1` checks both signatures, the `.exe.sha256` and that the two are one program |
| `Roomler Setup.app` (in the macOS tarball) | release-setup | sign-macos: bundle → notarise → **staple** (ticket survives tar) |
| `roomler.exe` (tunnel zip) | release-tunnel | sign-windows (was never signed before) |
| `roomler` (macOS universal, tunnel tarball) | release-tunnel | sign-macos: bare binary → notarise, **no staple** (Apple can't staple a loose Mach-O; curl\|tar installs never set quarantine, so unaffected) |
| every published asset | all three publish jobs | GPG `.asc` (when key configured) + SLSA provenance attestation (always) |
| `wintun.dll` | — | **never re-signed** — WireGuard LLC's Authenticode signature must survive; CI asserts it still says WireGuard |
| `.deb` contents | — | not signed (dpkg doesn't verify; apt-repo signing deferred until an apt channel exists) |

Payload-before-wrapper ordering matters: the on-disk `roomlerd.exe` is what AV
scans, what Task Manager attributes, and what an AppLocker/WDAC publisher rule
evaluates — an MSI-only signature covers none of that. The payload signing
step sits after `encoder-smoke` (fail before spending a signature) and before
the wintun staging (so a folder sweep structurally *cannot* touch the
third-party DLL). **Invariant: no step after payload signing may run
`cargo build` in that job** — a relink silently strips the signatures.

## 5. The composite actions

### `.github/actions/sign-windows`

Modes: `auto` (azure if the six variables are set, else local PFX, else none)
· `azure` · `local` · `off`. After signing it **verifies**: `signtool verify
/pa /all` on every file, RFC3161 countersignature present,
`expect-subject-contains` match. `require` (default: true on tag pushes)
turns "unsigned" into a job failure — a release tag can no longer silently
publish unsigned artifacts, which is also why the `-unsigned` filename suffix
is gone (it was computed from *secret presence*, before signtool even ran).
Every asset-name consumer (`agent_release.rs`, `updater.rs`,
`tunnel_release.rs`, `setup_release.rs`, `install.sh`, `install.ps1`) is
suffix-agnostic in both directions, so old published releases keep resolving.

`local` mode is the same code path with a different key: it imports the
self-signed test cert into the runner's `Root` + `TrustedPublisher` stores so
the identical strict verification runs. `azure/login` and
`azure/artifact-signing-action` are pinned to commit SHAs — they are the
closest thing to a signing key in this pipeline.

### `.github/actions/sign-macos`

All-or-nothing on the six Apple secrets (a partial set is a hard error —
half-configured used to be able to publish a signed-but-unnotarised `.pkg`
with **no warning**, which Gatekeeper rejects just as hard as unsigned).
`bundle-path` → sign + notarise + staple; `binary-path` → sign + notarise
(stapling a loose executable is unsupported by Apple). Verification includes
`xcrun stapler validate` and `spctl -a` asserting
`source=Notarized Developer ID` — the exact Gatekeeper path an end user hits.
release-setup additionally re-extracts its own tarball and re-validates, so
"the ticket didn't survive tar" can never ship.

**A signature is tried again when Apple's timestamp service does not answer (#5340).**
`codesign --timestamp` asks it once for each file, about ten times a release, and one silence
ended a release run. Every timestamped call here and in `release-agent.yml` goes through
[`scripts/signing/codesign-retry.sh`](../scripts/signing/codesign-retry.sh): five tries, none
started more than 300 s after the first, and only after codesign's words for a missing answer.
Any other failure ends the step at once. CI runs its test against a stand-in for `codesign`, and
fails a workflow that calls a timestamped `codesign` by itself. `stapler` has a helper of its own
(`stapler-retry.sh`). `productbuild`'s timestamp, `notarytool submit` and the Windows signer still
ask once.

### Which run signs

The three release workflows (`release-agent.yml`, `release-setup.yml`, `release-tunnel.yml`) share
one rule. A test build signs only what its dispatch names. Releases and their rehearsals sign as
ever:

| Started from | Windows | Mac |
|---|---|---|
| a tag | `signing_mode`, `auto` when nobody says; unsigned fails a release | Developer ID and Apple's notary |
| `master` (the weekly run and the seed rehearsals too) or `bump-*` | `signing_mode`, `auto` when nobody says | Developer ID and Apple's notary |
| any other branch: a test build | nothing; `signing_mode=azure` (or `local`) signs | no key and no request to Apple; `sign_macos=true` signs and notarises |
| any other kind of ref | nothing, whatever the inputs say | nothing |

[`scripts/signing/signing-decision.sh`](../scripts/signing/signing-decision.sh) decides it, the
`validate-version` job of each workflow hands the answer on, and the build jobs only read it.
Without its keys the daemon's Mac job signs ad hoc, which an arm64 program needs to start and which
names nobody; the wizard and the CLI keep the ad-hoc signature their build gave them. Where a job signs
in place and reuses compiled files (the daemon's Windows and Mac jobs, the wizard's Windows job), a
test build compiles its programs itself instead of taking over those of a run on the same tree,
because such a file could carry that run's signature. `require_signing=true` still fails a run whose
Windows artifacts end up unsigned. The wizard's re-seed after a release runs on `master` with
`signing_mode=off`, and stays off. CI's `signing-decision` job runs the table, and fails when a
signing step or a Mac key in one of the three workflows does not read the decision.

## 6. Rehearsal — prove everything without spending a cent

```powershell
# once: self-signed cert -> WIN_TEST_PFX_* secrets
pwsh scripts/signing/50-selfsigned-dev-cert.ps1 -PushSecrets
```

```bash
# artifacts-only runs (publish_release=false publishes nothing)
gh workflow run release-agent.yml  -f version=<v> -f publish_release=false -f signing_mode=local -f require_signing=true
gh workflow run release-setup.yml  -f version=<v> -f publish_release=false -f signing_mode=local
gh workflow run release-tunnel.yml -f version=<v> -f publish_release=false -f signing_mode=local

# negative test — the gate must FAIL, not warn
gh workflow run release-agent.yml -f version=<v> -f publish_release=false -f signing_mode=off -f require_signing=true
```

> ⚠️ **A green `publish_release=false` dispatch proves the BUILD, not the
> PUBLISH path.** Several gates only arm on a release run and are deliberately
> a tolerated warning on a dispatch — the Apple-credentials check is one. On
> 2026-08-23 an `azure`/`require_signing=true` dispatch went green on all five
> platforms; the tag cut minutes later **died in 10 s** on the Apple gate, and
> because `Publish GitHub Release` needs every build job, four healthy
> artifacts (both `.deb`, the `.msi`, the companion EXE) were built, signed,
> and published nowhere.
>
> So a dispatch cannot answer "will the tag publish?". Either accept that the
> tag is the first real test of the gates, or read the workflow for
> `github.ref_type == 'tag'` conditions and check each one by hand first.
> Corollary for anyone adding a gate: **make it observable on a dispatch**
> (warn with the same message it would fail with) so the rehearsal can see it.

Do **not** rehearse with throwaway `agent-v*` tags: a tag push publishes a
non-prerelease Release that the field fleet's next update check picks up (the
roomler.ai feed, every 4 h by default). `installer-smoke.yml` additionally runs the
payload-signing step in `local` mode on every master push once the
`WIN_TEST_PFX_*` secrets exist — free permanent regression coverage.

## 7. Verifying a release

```powershell
pwsh scripts/signing/90-verify-release.ps1 -Tag agent-v<version>   # Windows half
```
```bash
./scripts/signing/90-verify-release.sh --tag agent-v<version>      # macOS/Linux half
```

The PowerShell verifier also does an administrative extract of each MSI
(`msiexec /a`) and Authenticode-checks the **payload**, and asserts
`wintun.dll` still says WireGuard LLC. On the wizard's own EXE it also reads the file's bytes
with `scripts/signing/pe-dependent-load-flags.ps1`: `DependentLoadFlags` must be `0x800`, and
`secur32.dll`, `wintrust.dll` and `wtsapi32.dll` must not be in the import table, because they are delay-loaded. That EXE sits in the
person's Downloads and goes on to run elevated, so nothing it loads may come from there (FR-129
C). CI's Windows job runs the same script on the debug EXE, and `release-setup.yml` on the EXE it
signs.

Both halves check every file's **build provenance**, the `.sha256` and `.asc` sidecars and the
release key included, and a file with no attestation fails the gate (#4914). The release workflows
attest exactly the folder they publish (`subject-path: 'release/*'`, after the GPG step,
`.github/workflows/release-agent.yml:3827`), so a file without one is not what the build
published: a hand upload or a swap. Provenance has two eras. GitHub keeps an attestation with the
owner it was made under, and the repository's move from the user `gjovanov` to the `roomler`
organisation on 2026-12-08 at 20:45Z left the older ones with the user:

| A release built | Verifies with | Measured |
|---|---|---|
| after the move (the first: `tunnel-v0.4.246`) | `gh attestation verify <file> --repo roomler/roomler-ai` | all 19 files of `tunnel-v0.4.246` |
| before it (the last: `agent-v0.4.246`) | `gh attestation verify <file> --owner gjovanov --signer-repo gjovanov/roomler-ai` | 36 of the 37 files of `agent-v0.4.246`; `--repo` with either slug answers HTTP 404 |

Each file tries the first form, then the second, and its line says which one verified
(`provenance()`, `scripts/signing/90-verify-release.sh:97`; `Test-BuildProvenance`,
`scripts/signing/_common.ps1:145`). The run ends with a count for each form. The era is a file's,
not a release's: an attestation is looked up by the file's digest, and `roomler-release-pubkey.asc`
has the same bytes in every release, so on `agent-v0.4.246` it verifies in both forms, the first
through `tunnel-v0.4.246`'s attestation. A person tells the
era by the release's publish date, since the attestation is made in the job that publishes it, or
simply runs the first form: on a file built before the move it answers HTTP 404. The updater never
reads an attestation (§7b), so the move changed nothing for the fleet. Manual user-level checks:

```powershell
Get-AuthenticodeSignature "$env:ProgramFiles\Roomler\roomlerd.exe"   # Valid, G ROX LTD
```
```bash
spctl -a -vvv -t install roomlerd-<v>-aarch64-apple-darwin.pkg  # source=Notarized Developer ID
gh attestation verify roomlerd-<v>-x86_64-unknown-linux-gnu.deb --repo roomler/roomler-ai
# a release built before 2026-12-08 20:45Z (agent-v0.4.246 and older):
gh attestation verify roomlerd-<v>-x86_64-unknown-linux-gnu.deb --owner gjovanov --signer-repo gjovanov/roomler-ai
curl -fsSL https://github.com/roomler/roomler-ai/releases/latest/download/roomler-release-pubkey.asc | gpg --import
gpg --verify <asset>.asc <asset>
```

## 7b. What the AGENT verifies before installing an update

§7 is a human checking a release. This is the machine refusing one. The gates
live in `updater::download_asset`, each fails closed where it applies, and
every failure is the same benign outcome: the file is discarded and the agent
keeps the version it is already running.

| Gate | Module | Answers | Enforced on |
|---|---|---|---|
| Authenticode + publisher name | `code_signature::verify_publisher` | *Whose* bytes are these? | Windows |
| Detached `.asc` vs the signing subkey **pinned in the binary** | `pgp_verify::verify_release_artifact` | *Whose* bytes are these? | Linux, macOS (`.deb`, `.pkg`, tarball) — the `.asc` is **required**. Since FR-97 P6b it lives in tunnel-core, and the tunnel CLI's `roomler self-update` requires it too, on every OS |
| Embedded version vs manifest claim | `artifact_version::verify_artifact_version` | *Which release* are they? | every installable: the `.msi`, and since FR-97 P6a the `.deb`, `.pkg` and tarball |

Before any of them, the asset's name is checked: an asset's name must be a plain file name
(`plain_file_name`, `agents/roomlerd/src/updater.rs:1738`). Any other name is refused before
anything is downloaded or written. Where the manifest comes from does not change these gates. The
update check, the tray refresh, the Linux companion's sync and a pinned release all read it from
the update feed on roomler.ai (#3818), and a pinned release can also come from GitHub's by-tag
endpoint. Every one of them goes through the same `download_asset`.

**Neither is sufficient alone, and the second is the less obvious one.**
`is_newer` decides to upgrade by reading the **manifest's** tag, while the
signature verifies the **artifact** — so before the version binding existed,
a tampered manifest could advertise `agent-v0.3.0-rc.999` and point
`browser_download_url` at a genuinely-signed **older** MSI. Signature: valid,
it really is ours. `is_newer`: 999 beats everything in the field. Result: the
whole fleet downgrades into a version whose exploit is public, with nothing
untrue said about the bytes at any point.

The binding works because the MSI's `ProductVersion` sits **inside the signed
envelope** — editing it invalidates the Authenticode signature the first gate
already enforces. Equally, the signature is what makes the embedded version
unforgeable. Neither gate means much without the other.

**On Linux and macOS the bytes are authenticated by a detached `.asc`.** A
`.deb`, `.pkg` or tarball update is refused unless its detached `.asc`
verifies against the signing key **pinned in the binary** — a key fetched from
the release alongside the artifact would be the same-channel trust failure as
the SHA256. The sidecar is *required*: it is fetched from `<asset-url>.asc`
over the same channel as the artifact, which is sound precisely because of the
pin — a channel can withhold a signature but cannot mint one, and withholding
is a refusal. Live-proven on the rc.481 and rc.482 macOS updates, which logged
`installer .asc verified against the pinned release signing key` (FR-7).

**Since FR-97 P6a the release is bound there too.** Until then
`verify_artifact_version` had no reader for a version inside a `.deb`, `.pkg`
or tarball, reported `Unsupported`, and the update proceeded — so a
genuinely-signed *older* package offered under a newer manifest claim
installed. Measured on 0.4.143 before the fix: a feed offering `agent-v0.4.999`
with the signed 0.4.142 `.deb` passed the `.asc` gate and was staged for
install (FR-97 §8). Each format now states its own version inside the signed
bytes, and the updater refuses when it disagrees with the tag
(`updater.rs:1705`):

| Format | Where the artifact states its version | Read by | Anchor |
|---|---|---|---|
| `.msi` | `ProductVersion` in the `Property` table | the Windows Installer database API | `artifact_version.rs:482` |
| `.deb` | `Version` in its control file, `0.4.142-1` — the Debian revision (cargo-deb's `-1`) and any epoch dropped, a `~` read back as `-` | `dpkg-deb --field`, from the dpkg the updater requires before it picks a `.deb` | `artifact_version.rs:288` |
| `.pkg` | `version` on the component `PackageInfo`'s `<pkg-info identifier="com.roomler.agent">` | `pkgutil --expand` into a fresh directory | `artifact_version.rs:429` |
| tarball | its one top directory, `roomlerd-<version>-<target>` | `tar -tzf`, which the tarball install runs anyway | `artifact_version.rs:386` |

```mermaid
flowchart LR
    M["manifest<br/>tag · asset URL · digest"] --> N{"is_newer(tag)?"}
    N -->|no| U["up to date"]
    N -->|yes| D["download"]
    D --> H{"digest<br/>(transport only)"}
    H -->|mismatch| X["discard ·<br/>keep the current version"]
    H --> S{"WHOSE bytes?<br/>Authenticode + publisher · Windows<br/>.asc vs the pinned key · Linux, macOS"}
    S -->|no| X
    S --> V{"WHICH release?<br/>the version inside the signed bytes<br/>= the tag's"}
    V -->|"mismatch · unreadable"| X
    V -->|"Unsupported: the switch off,<br/>or a .deb with no dpkg-deb"| I["install"]
    V -->|bound| I
```

⚠️ **`Unsupported` is not a refusal.** It means nothing was proved either way:
a `.deb` on a host with no `dpkg-deb` (whose install would fail anyway), or
`ROOMLERD_ARTIFACT_VERSION_CHECK=0`. Logged at INFO and the install proceeds.
An **unreadable** artifact *is* a refusal — it is about to run as root, and
nobody can say what it is.

⚠️ **A wrong reader refuses every update, fleet-wide.** So the three new
readers sit behind `ROOMLERD_ARTIFACT_VERSION_CHECK=0` (the MSI's, older and
proven, does not), and each was read against the real artifacts of the last
three releases before it shipped: 12 Linux artifacts × {their own release,
a neighbour, a fabricated `0.4.999`} gave 12 binds and 24 refusals, and the
three `.pkg`s on a Mac 3 binds and 6 refusals (FR-97 §8).
Re-check after any change to a reader, or to how the release workflow names
and versions its artifacts:

```bash
gh release download agent-v<version> --repo roomler/roomler-ai --pattern 'roomlerd-*' --dir /tmp/rel
for f in /tmp/rel/roomlerd-*.deb /tmp/rel/roomlerd-*.tar.gz; do   # the .pkg on a Mac
  roomlerd artifact-version "$f" agent-v<version>                 # hidden: bound / refused / unsupported
done
```

The `.deb`'s `Package` field is deliberately **not** bound (every published
daemon `.deb` says `roomlerd`). A feed that swapped in the companion's `.deb` at
the same version would gain a freeze, which withholding the update gives it
anyway, while a name check would be one more way to refuse every update. The
`.pkg` reader names `com.roomler.agent` for a different reason: a product
archive can carry several components, and it must read the right one.

The key, verified 2026-08-24 against `agent-v0.3.0-rc.458`: an ed25519 primary
`[C]` (certify-only, offline, `D654B016256FD92A81634A0E2AD1E9F025973A7F`)
with an ed25519 `[S]` signing subkey
(`5DB8221F546288DE780C10D3A2C53E5FE6FA485A`), both valid to 2028-08-22; a
flipped byte yields `BAD signature`.

⚠️ **What is pinned is the SUBKEY's raw ed25519 point**
(`pgp_verify::PINNED_RELEASE_SIGNING_KEY`), not the offline primary. This
section once weighed exactly that choice on **revocability**: pinning the
primary would let a compromised subkey be revoked and replaced without touching
the fleet, whereas a pinned raw key can only be rotated by a fleet-wide update
signed with the very key being rotated. The raw pin is what shipped, so a new
signing subkey reaches the fleet only inside an update signed by the one it
replaces. Keep the primary offline and treat the subkey as the fleet's root of
update trust on these platforms.

⚠️ **A release without its `.asc` freezes Linux and macOS updates.** The
release workflow skips GPG signing gracefully when its secret is absent; with
the sidecar required, that grace becomes a refusal on every Linux and macOS
agent — loud (a refusal plus the sentinel), which is intended, but a freeze
all the same.

⚠️ **The `MAJOR.MINOR.RC` mapping has two copies.** Windows Installer's version
is three numeric fields, so `0.3.0-rc.458` cannot be stored literally;
`release-agent.yml`'s "Derive the MSI ProductVersion" step maps it to `0.3.458`
and `artifact_version::msi_product_version_for` reproduces that mapping. If
they diverge, **every agent refuses every update** — a silent fleet-wide
freeze, not an error. Re-check the Rust side against a real artifact after any
change to either:

```bash
gh release download agent-v<version> --repo roomler/roomler-ai \
  --pattern '*perMachine*.msi' --dir /tmp
ROOMLER_TEST_MSI=/tmp/roomlerd-<version>-perMachine-x86_64-pc-windows-msvc.msi \
ROOMLER_TEST_MSI_TAG=agent-v<version> \
  cargo test -p roomlerd --lib -- --ignored real_published_msi
```

The same freeze risk applies to the signing gate: a release that ships an
unsigned or mis-signed Windows artifact does not error, it just stops updating
the fleet. The `require` mode in `.github/actions/sign-windows` is what
prevents that reaching a release tag — do not weaken it.

**The setup wizard makes the publisher check too, and the version check not**
(#3246). `code_signature::verify_open_publisher` reads through a handle the
wizard holds, on the MSI, the desktop companion, and every file but plain text
in the Windows tunnel zip; [installation.md](installation.md) has what happens on
each path and why the check that counts runs elevated. The wizard binds no
version, so a hostile server
can offer it an older signed MSI under its own tag: the signature says whose, not
which.

## 8. Enterprise pilot path (before/without the public cert)

`50-selfsigned-dev-cert.ps1` + `51-trust-dev-cert.ps1` produce a self-signed
cert and the GPO / Intune recipes to trust it on a managed fleet — import the
`.cer` into **both** *Trusted Root Certification Authorities* and *Trusted
Publishers* (Intune needs a Custom OMA-URI profile for the TrustedPublisher
store; the built-in template only targets Root). This unblocks
AppLocker/WDAC-gated pilots (CORP1/CORP3-style) today. Remove the trust entries
when the pilot ends; artifacts signed with the dev cert must never be
published.

## 9. Identity alignment

The cert subject and every packaging surface must agree, or Windows shows one
name in the UAC prompt and another in Add/Remove Programs. Current sweep
(all `G ROX LTD`):

- `agents/roomlerd/wix/main.wxs` + `wix-perMachine/main.wxs` — `Manufacturer` (2× each)
- `agents/roomlerd/build.rs` + `agents/roomler-cli/build.rs` — `CompanyName`, `LegalCopyright`
- `agents/roomler-desktop/tauri.conf.json` + `agents/roomler-setup/tauri.conf.json` — `bundle.publisher`, `bundle.copyright`
- both `[package.metadata.deb]` blocks — `maintainer`, `copyright`

The `AZURE_SIGNING_EXPECT_SUBJECT` variable enforces the cert side: if the
issued subject ever stops containing the expected CN, every signing call fails
verification instead of quietly shipping a different publisher.

⚠️ **macOS is the exception, and no sweep here can fix it.** The Developer ID
team is **`G ROX EOOD`** (`4TG7586MY5`). Apple enrols against the company's
D-U-N-S record, and D&B holds it under the Latin form of the registered
Bulgarian name — EOOD is the Bulgarian legal form, LTD its English rendering:
one company, UIC `205174895`. So Gatekeeper and the macOS installer name
`G ROX EOOD` while every Windows and Linux surface names `G ROX LTD`. Aligning
them means changing the D&B record, not a file in this repository.

`LICENSE` deliberately still names Goran Jovanov — transferring the MIT
copyright grant to the company is a legal decision, not a packaging one.

## 10. Version info

`roomlerd.exe` and `roomler.exe` embed a full `VS_VERSION_INFO` via
`build.rs` + `embed-resource` (`compile_for` → per-binary
`rustc-link-arg-bin`, chosen because `winres`/`winresource` link-lib
directives would propagate a *second* version resource into the Tauri EXEs
that depend on these crates). `FILEVERSION` uses the same `MAJOR.MINOR.RC`
remap as the MSI ProductVersion (`0.3.0-rc.238` → `0.3.238.0`), so file
version and installer version always agree. `roomler_msi_ca.dll` (#3375) is a
`cdylib` with no binary, so its `build.rs` uses `compile_for_everything`
(`rustc-link-arg`), which reaches the crate's own artifacts only; nothing
depends on it. The Tauri configs inherit the
workspace version (the hardcoded `rc.30`/`rc.197` pins are gone).

## 11. Renewal / rotation

- **Azure**: nothing to renew — leaves rotate automatically every ~3 days;
  the *identity validation* itself expires per CA policy and the profile
  stops issuing when it does. If signing starts failing with a validation
  error, re-run the portal validation (`15-azure-identity-status.ps1` to
  watch) — account, profile name, OIDC wiring and repo variables all stay.
- **Apple**: Developer ID certs live 5 years; the ASC API key doesn't expire
  but can be revoked. Re-run `60-apple-setup.sh` for either.
- **GPG**: subkey expires per `GPG_EXPIRE` (default 2y); extend or mint a new
  subkey with the offline primary, then re-run `70-gpg-release-key.sh export
  --push`.
- If the Azure *subject* ever changes (rename, re-registration), update
  `AZURE_SIGNING_EXPECT_SUBJECT` **and** do the §9 sweep in the same PR.
