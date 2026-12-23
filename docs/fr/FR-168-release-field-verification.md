# FR-168: A release is field-verified from the repository's own tools — an update push from the root CLI, and a revocable viewer grant in place of a person's browser

**CLOSED 2026-12-23** (#5082). The scope is cut to Part A, by the operator's ruling of 2026-12-23: `roomler update
push` is live and field-verified from the release host on 0.4.252. Parts B (the viewer grant) and C (the release's
read end to end) are dropped and were never started, so a release's remote-desktop read still needs a signed-in
browser.
The three criteria not met stay open boxes below, pinned in `scripts/fr-ac-debt-baseline.txt`.

**Anchors:** master `99b06ced17` (closed 2026-12-23): this spec is the record of the work, and its line anchors read at
that commit, except the design, which reads at the commits named below.

**Issue:** [#5082](https://github.com/roomler/roomler-ai/issues/5082) · **Status before the close:** claimed 2026-12-19, from the 0.4.250
release's field verification. Reviewed the same day ([Review r1](#review-r1-2026-12-19): sound with changes, every
finding folded in below). D1 to D8 are ruled. P1 with P2, Part A, is built and live in 0.4.251 (#5086); its field
read ran on 2026-12-20 ([field log](#field-log)). Parts B and C are not started.

**The design's anchors:** master `dc766e3748` (2026-12-19). Every `file:line` below reads at that commit, except in the field log's
entries of 2026-12-20, which read at master `1cd2b06379`, the code of the deploy they read, and in its entry of
2026-12-21, which reads at master `b019cc4bb1`, the code of the deploy it read.

## Goal

A release's field verification runs end to end from the repository's own tools, with credentials that are scoped,
revocable and audited. No step depends on a private script, and none depends on one person's signed-in browser being
connected.

Two steps of it rest outside the repository today. The first is pushing an update to a device by hand. The second is
the remote-control read made after a release is published. This FR gives each a road inside the repository.

**What the roads give, stated as it is.** Neither part adds a permission bit, and neither gives a person a right their
role lacks. Both give **root on a flagged host** an act it does not have today, done in the name of that host's owner:

| Part | What root on a flagged origin gains | What bounds it |
|---|---|---|
| A, the push | pushing an update, as the origin's owner, to devices that owner may already push from a browser (`MANAGE_AGENTS`). The right is not new; the road is | the origin's own flag; named targets only; no `force` and no downgrade; a push goes only where the device waits for live work; one audit row per target |
| B, the grant | a **view** of each device whose own row names that origin, as the origin's owner. Root on the origin has no view of another device today. Where a device also opts into unattended grant sessions, nobody at it is asked | the origin's flag **and** the device's own opt-in; view only; 1 to 8 devices, at most 2 h, 10 sessions; the device's indicator names an automated read for the owner; revocable, audited, and ended with the owner's right |

A flag on an origin means something only on a **system install**, whose agent token only root or SYSTEM can read. On
an attended install the person signed in can read the token and act as the origin, so the device page and the docs warn
against setting either flag there (whether the server can tell the two apart is an open item).

**Not a Mac, yet.** Part A pushes only a device that waits for live work, and no Mac advertises `update-wait` until
FR-156 P2c. Until P2c ships, every Mac is refused `would_cut` and waits for its own updater (6 h for the root helper,
FR-151). On macOS a pin is ignored as well: the helper installs the latest release
(`agents/roomlerd/src/updater.rs:5299-5307`). FR-156 P2c is sequenced ahead of this FR's push of a Mac (D3).

## Evidence

### 1. No road pushes an update that a release can rely on

The server has the push: `POST /api/tenant/{tid}/agent/{aid}/update` and its bulk twin `POST …/agent/update`
(`crates/modules/fleet/src/lib.rs:521-522`). They are `agent::trigger_agent_update` (`crates/modules/fleet/src/agent.rs:2536`)
and `agent::trigger_agents_update` (`:2630`), both gated on `MANAGE_AGENTS`. They send `rc:agent.update`
(`crates/remote_control/src/signaling.rs:2874-2875`) with FR-156's deadline (`push_deadline`, `agent.rs:2469`).

| What | Today |
|---|---|
| Who calls the route | a signed-in browser (the device page's button), or a script holding an admin's session |
| The release's road | a private script on the coordination host, outside the repository, that held an admin's session. An unrelated disk cleanup deleted it on 2026-12-14. Since then, no release has pushed: every row waited for its own updater, 4 h on Windows and Linux and 6 h for a Mac's root helper (FR-151) |
| The root CLI on a fleet host | `roomler exec`, `roomler ssh`, `roomler peers`, `roomler devices --json`. It has no update verb |
| A device with remote execution off (a Mac laptop) | can be pushed from the web UI and nothing else. `roomler exec` cannot reach it, and should not: exec is a root shell |
| The record a push leaves | one tracing line per request (`agent.rs:2583-2587`, bulk `:2729-2734`), no audit row. A `kubectl logs` read of a replaced pod finds nothing (`docs/permissions.md` §3, "A log line is a notification, not an audit trail") |

### 2. The remote-control field read needs one person's signed-in browser

The read after publication is a real browser running the real web app against a real device. 0.4.250's reads were
#5064's `sctp_packet=1188` on a relayed session, and #5039's heartbeat fields. Both were driven through a
browser-automation extension in the operator's own signed-in desktop browser. On 2026-12-19 that browser was not
connected, and both reads were **not run, twice**.

FR-167's lane L6 already has a headless rig (`docs/rc-field-rig.md`): `ui/e2e/rc-browser-class.spec.ts` opens one
session in one browser class, `scripts/rc-rig.cjs` schedules them, and `scripts/rc-pair.cjs` reads the device's
lines. It sends no input unless `RC_CLASS_INPUT=1` is set (`docs/rc-field-rig.md:128`), and it signs in the way a
person does:

| Step | Where | The credential |
|---|---|---|
| The viewer's sign-in | `signIn`, `ui/e2e/rc-browser-class.spec.ts:257` | `E2E_VMTEST_EMAIL` / `E2E_VMTEST_PASSWORD` (`docs/rc-field-rig.md` §2.2) |
| The device's lines | `scripts/rc-pair.cjs:984`, `GET …/agent/{aid}/logs` (`list_for_agent`, `crates/modules/fleet/src/agent_log.rs:249`, `MANAGE_AGENTS`) | `RC_PAIR_TOKEN`, or a sign-in with `RC_PAIR_EMAIL` and `RC_PAIR_PASSWORD` |

An automated release must not sign in with a password against production. The session that sign-in yields is an access
JWT that carries every right its account holds, and that nothing can revoke before it expires: **user sessions are
irrevocable** (`docs/known-issues.md`, no `token_epoch`).

### 3. What already exists, and why none of it is the road

| Existing surface | What it gives | Why it is not the road |
|---|---|---|
| The push routes | the push, its pin guard (FR-2), FR-67 P7's refusal, FR-156's deadline | reachable only with a user session |
| `roomler exec`'s CLI leg (`handle_agent_exec_request`, `crates/modules/fleet/src/socket.rs:1392-1408`) | a root CLI acting through its daemon's authenticated control socket. The principal is the origin's owner. `can_originate` must be set on the origin (`crates/modules/fleet/src/agent_exec.rs:338-347`), and the target's own `exec_policy` decides the target (`agent_exec.rs:306-308`) | it runs commands. Using it to run a target's updater needs `EXEC_DEVICE` and exec on the target, which is a root shell for a narrower act, and it reaches no device with exec off. Its shape, a flag on the origin and a policy on the target, is the one both parts below follow |
| FR-51's ephemeral enrollment keys (`TokenType::EphemeralEnrollment`, `crates/services/src/auth/mod.rs:53`) | a token type with its own audience, whose row decides on every use, minted for an issuer whose right is re-checked (`issuer_may_enroll`, `crates/modules/fleet/src/agent.rs:164`), revoked with the issuer's membership (`revoke_minted_by`, `crates/services/src/dao/enrollment_key.rs:184`) | it enrolls. It is the **pattern** the field session below follows |
| FR-52's external access (`docs/external-access.md`) | a session for someone outside the org, on a connect code and a password the device holds | a password again, a signed-in account, and a consent prompt titled "from OUTSIDE your organization" |
| FR-163's re-check (`crates/modules/remote/src/access.rs:149`, `:224`) | every live session decided again within `rc.access_recheck_secs` (60 s) on every pod, **while `rc.access_ends` is on**: the re-check is not spawned with it off (`access.rs:221-228`) | it ends a person's lost access. A grant's own end cannot rest on another FR's switch, so Part B runs its own pass |

## Design

### The shape

```mermaid
flowchart LR
    subgraph host["A fleet host, a system install (one roomlerd, as everywhere)"]
        direction TB
        SCRIPT["scripts/release-field-read.cjs"]
        CLI["roomler (root CLI)"]
        D["roomlerd<br/>its control socket, its agent token"]
        RIG["the L6 rig<br/>headless browser, the real web app"]
    end
    subgraph server["The server (coordinates, never carries plaintext)"]
        direction TB
        UPD["the push<br/>rc:update.request leg, beside the web route"]
        GR["field grants<br/>minted only over a control socket"]
        FLD["/api/field/* and /ws?role=field<br/>all a field session reaches"]
        AUD["update_audit<br/>field_grant_audit, remote_audit"]
    end
    T["the release's devices"]
    SCRIPT -->|"update push, field-grant mint, session, revoke"| CLI
    CLI -->|"LocalAPI, the system socket"| D
    D -->|"rc:update.request, rc:grant.request"| UPD
    D --> GR
    UPD -->|"rc:agent.update with a deadline"| T
    SCRIPT -->|"a 15-min field session, in its environment"| RIG
    RIG -->|"the field page, TURN, the logs read"| FLD
    FLD --> GR
    RIG <-->|"the session, P2P or relayed ciphertext"| T
    UPD --> AUD
    GR --> AUD
```

Three parts. A and B each close one gap, and C runs both end to end. Part A is built first, alone (P1 with P2): it
needs a server roll and a new agent on the origin only.

### Part A: `roomler update push`, the CLI leg of the existing push

The CLI asks its own daemon, and the daemon asks the server over its own control socket. This is the shape of
`roomler exec`'s leg, so the CLI holds no user credential of its own.

```mermaid
sequenceDiagram
    participant C as roomler (root CLI)
    participant D as roomlerd on the origin
    participant S as Server (fleet)
    participant T as Target roomlerd
    C->>D: LocalAPI UpdatePush (named targets, pin)
    D->>S: rc:update.request over its control socket
    S->>S: the switch, then the origin live in this org
    S->>S: the origin owner is a member and holds MANAGE_AGENTS
    S->>S: the origin's cli_origin.update_push is set
    loop each named target
        S->>S: resolved live in this org, else not_found
        S->>S: the pin ordered against the device, no force
        S->>S: a pin the device already runs: up_to_date
        S->>S: FR-67 P7, the live-work rule
        S->>S: one update_audit row, written before any send
        alt the push will wait
            S->>T: rc:agent.update with deadline 7 h and a push_id
        else the device already runs the pin
            Note over S: up_to_date, not a refusal, nothing sent
        else it would cut, or any other refusal
            Note over S: refused with its code, nothing sent
        end
    end
    S-->>D: rc:update.response, one result a target
    D-->>C: the results, exit status non-zero on any refusal
```

| Gate | Rule | Why |
|---|---|---|
| The caller of the LocalAPI verb | the same bar as `Request::ExecRemote`. `person_may` (`crates/localapi/src/lib.rs:3903`), exhaustive with no `_` arm, answers `false` for it (`:4004`), so only the system socket (root, SYSTEM or the daemon's own administrators) reaches it. The new verb goes on that side by hand, is listed beside it in `handle`'s exhaustive arm for async verbs (`:4233`), and is dispatched beside it (`:4480-4485`) | the verb acts with the origin owner's right, so a person on the host must not borrow it |
| The server switch | `rc.update_request` (`ROOMLER__RC__UPDATE_REQUEST`), off by default. Off answers `disabled` | a kill without a roll of the fleet |
| The principal | the origin device's `owner_user_id`, read from its **live** row in the socket's own org, never from the wire. A removed origin has no principal | `EXEC_DEVICE` is decided against a real person the same way (`socket.rs:1396-1406`) |
| The right | `MANAGE_AGENTS` for that person in that org, read at each use. FR-163's rule applies: an owner who is no longer a member is no principal | the right the web route asks. **No new bit** |
| The origin | `Agent.cli_origin.update_push`, a new device flag, off by default. Only a `MANAGE_AGENTS` holder sets it, through `PUT …/agent/{aid}/cli-origin`, which decides its gate before it reads the body or the id. The device page shows it with the system-install warning. (Not named `OriginPolicy`: `crates/core/src/origin.rs:24` is the cookie-origin rule) | without it, one compromised laptop of an admin's could push the admin's whole fleet. `can_originate` guards exec the same way |
| Each target | **named** in the request, by hex id or exact name as `resolve_exec_target` resolves (`docs/fleet-rpc.md`, CLI), and resolved **live** within the socket's org. A foreign id is `not_found`. There is no "every device" form, and no label or OS selector, in v1 | `is_member` is not authorization, and a root CLI gets no fleet-wide form |
| The origin itself | a target only when it is the request's **only** target, else `self_not_alone`. Its daemon restarts under the caller, so the LocalAPI answer may never come and nothing after it in the same run can rely on the daemon. Part C sends it last, after its revoke | a run that pushed its own origin mid-way would lose its `finally` revoke, and its grant would live to its end |
| The pin | FR-2's guard, `pin_refusal` (`agent.rs:2376`), with **no `force`**, and stricter than the web route's: a pin outside the release grammar `(agent-)?v?N.N.N(-rc.N)?` (ASCII digits, at most 32 characters; PR review r1: `release_ord` read `0.4.251-<anything>` as 0.4.251, and the pin went verbatim into the device's by-tag URL), refused as a whole before any target is read, a pin `release_ord` (`agent.rs:2332`) cannot order, or a device whose reported version it cannot order, is refused `pin_unordered`. `pin_downgrade` lets an unknown ordering through (`agent.rs:2355-2366`), which the web route keeps for an admin's judgement; a CLI must not, because a daemon that installs in process honours a pin and a Linux package installs over a newer one. (The forwarders, every Mac and a Linux per-user daemon under its root helper, drop the pin: `updater.rs:5299-5316`). FR-2's guard lets an equal pin through as a re-install; the CLI does not since 2026-12-21: a pin that `release_ord` orders equal to the device's reported version (`0.4.251`, `v0.4.251` and `agent-v0.4.251` all equal a reported `0.4.251`; an `-rc.N` pin equals only the same rc) is answered `up_to_date`, after the pin's refusals and before FR-67 P7's word and the live-work rule, and nothing is sent. A daemon takes a pinned push without its own up-to-date check, so the same release was installed again, a restart (the operator's ruling of 2026-12-21; [field log](#2026-12-21-5090s-field-read-a-pinned-push-to-a-device-already-on-it)) | a downgrade stays an admin's act in a browser, and a release script that pins the fleet restarts nobody who is current |
| The device's word | FR-67 P7's `device_refusal` (`agent.rs:2448`) | as the web route |
| **The live-work rule** | the push goes only if it will wait: `rc.update_wait` is on **and** the target advertises `update-wait` (`RpcCap::UpdateWait`, `crates/remote_control/src/models.rs:1291`, matched by equality). Its deadline is the periodic budget, 7 × 3600 s, always (D2). Otherwise the target is refused `would_cut` and nothing is sent. There is no override in v1 (D3) | below |
| The record | one `update_audit` row per target per attempt, refusals included, every row of a request written in one write **before** any send and completed after the sends. A request refused as a whole (the rate, its size, its pin, the origin, the principal, the flag) resolves no target, so it leaves **one** row naming the request (`(N named) a, b, …`), not one per name (PR review r1) | a push that left no row cannot happen, even when the pod dies between the two |
| The rate | one request per origin per 60 s, charged before anything in the request is read, and at most 1,000 named targets as sent (the bulk route's page). A refused request writes its `rate_limited` row only as the origin's first refusal of the window, since every frame is a task of its own (PR review r1). The request id a row keeps is cut to 64 characters, a name to 128, a pin to 32 | the agents' own 5-min install-storm cooldown stays the fleet's guard |

**The result a target gets.**

| Field | What it says |
|---|---|
| `delivered` | `true` when a live socket of the device on this pod took the frame |
| `not_delivered` | when `delivered` is `false`: `offline` (no pod holds the device's socket) or `other_pod` (one does, not this one). `Hub::send_to_agent` sees this pod's sockets only (`crates/modules/fleet/src/hub.rs:3528-3536`), and tenant affinity makes `other_pod` a roll's window, so the script retries it after 60 s |
| `waits` | whether the device waits for live work (the push's `deadline_secs` is above 0 and it advertises `update-wait`) |
| `push_id` | the push's id, the join to FR-67's outcome and FR-156's word |
| `refused` | the code, when refused: `disabled`, `forbidden`, `origin_not_allowed`, `not_found`, `self_not_alone`, `pin_downgrade`, `pin_unordered`, FR-67 P7's codes, `would_cut`, `rate_limited`, `too_many_targets`. Since 2026-12-21 also `up_to_date`, which is not a refusal: the device already runs the pinned release, and nothing was sent. It rides this field, with its `reason` naming the version, because a 0.4.251 CLI prints `refused` and `reason` and drops a field it does not know |

**Waiting is reported, not waited out.** `roomler devices --json` carries each device's `update_wait` word
(`AgentCaps::update_wait`, `crates/remote_control/src/models.rs:508`, `UpdateWaitWord` at `:2364`), so the script
reports a row that reads `waiting`, with what it waits for, and moves on instead of blocking up to 7 h.

**Why the live-work rule is the whole safety of Part A.** A push today does different things to live work on each OS:

| Device | What a push does today | What the CLI leg does |
|---|---|---|
| Windows, a Linux system install, advertising `update-wait` (FR-156 P2b) | waits for live work up to the push's deadline, then FR-156's notice (P3) and the install. With nothing live, it installs at once | pushes, with the 7 h deadline. That is the periodic budget, so a CLI push is never harsher than the device's own updater, only sooner when the device is idle |
| An older agent, or `ROOMLERD_UPDATE_DEADLINE=0` (no `update-wait`) | installs at once, over everything | refuses `would_cut` |
| `rc.update_wait` off on the server | every push carries `deadline_secs: 0` (`push_deadline`, `agent.rs:2469-2476`) | refuses `would_cut` for every target |
| A Mac | the daemon forwards the push to the root helper's wake file (`forward_triggers_to`, `agents/roomlerd/src/updater.rs:5278`), and a push the root half recorded **forces over both halves** (`docs/installation.md`, "macOS: the root update helper's gate (FR-151)"). No Mac advertises `update-wait` until FR-156 P2c | refuses `would_cut`. Nothing in v1 pushes a Mac from the CLI; FR-156 P2c is what will (D3) |

**What Part A does not change.** The web routes keep `force` and their own deadline, and FR-156 owns their arm (D8).
P1 makes them write `update_audit` rows too, so both roads leave the same record.

**`update_audit`.** A new collection with a 90-day TTL, like `exec_audit`. It holds one row per target per attempt, and one row for a request refused as a whole:

| Field | What it holds |
|---|---|
| `road` | `web` or `cli` |
| `caller` | the user the push acts for |
| `origin_agent_id` | the CLI leg's origin |
| `target` | the target device |
| `pin` | the pinned release, if any |
| `deadline_secs` | the push's deadline |
| `push_id` | the push's id |
| `delivered`, `not_delivered` | as in the result; `pending` until the send completes the row |
| `waits` | whether the device waits for live work |
| `refused_code` | why the target was refused, when it was; `up_to_date` (since 2026-12-21) when it already ran the pinned release and nothing was sent |

`push_id` joins it to FR-67's outcome. Reading it needs `MANAGE_AGENTS`. A failed write is logged and the push goes on,
as for every other audit collection (`docs/permissions.md` §3's table). On the CLI road the row is inserted before the
send, so a failed insert is logged and the push goes on with its tracing line, exactly as a web push does today.

### Part B: the field grant, a view for the rig

A **field grant** is a row (`field_grants`) that the root CLI mints over its origin's control socket, and nothing else
mints (D6). It is minted for the origin's owner, its **issuer**, scoped to one org and 1 to 8 devices that each name
that origin, and lives at most 2 h with 10 sessions (D4). It opens remote-control sessions to those devices with the
`VIEW` ceiling, and its row decides on every use. Every authorization decision is the issuer's; the grant is the
session's **identity** (D1).

| A grant may | A grant may not |
|---|---|
| open a remote-control session to a listed device, decided for the issuer by `resolve_session_authz` (`crates/modules/remote/src/controller.rs:799`, with `REMOTE_CONTROL` at `:1011`), under the device's consent mode, never the owner's (below) | reach a device not on its list, or one outside its org: both 404 |
| view (`Permissions::VIEW`, `crates/remote_control/src/permissions.rs:16`) | input in v1 (the rig sends none, `docs/rc-field-rig.md:128`), clipboard, files, audio, recording or privacy mode (`permissions.rs:17-30`), whatever the issuer may |
| read a listed device's row (online, build, caps) and fetch TURN credentials for it | break-glass: `override_reason` is stripped server-side, so a grant session is never forced |
| read a listed device's lines with the `agent.logs` scope, while the issuer holds `MANAGE_AGENTS` | exec, SSH, tunnels, the overlay, file transfer, chat, any write to settings, roles, members, policies or devices, an update push |
| post the viewer's own records | any route outside `/api/field/*`, or any user socket's work |

**Who opts in: the origin flags, the target names.** This is exec's shape (`can_originate` on the origin, the policy on
the target, `agent_exec.rs:306-347`):

| Row | Field | Set by | Cleared by |
|---|---|---|---|
| The origin | `cli_origin.field_view`, a boolean, off by default | `MANAGE_AGENTS` and `REMOTE_CONTROL` | `MANAGE_AGENTS` alone |
| The target | `field_view.origins`, the origin devices whose owner may mint a grant naming it. Empty by default, and empty admits none: there is no "every origin" value | `MANAGE_AGENTS` and `REMOTE_CONTROL` | `MANAGE_AGENTS` alone |
| The target | `field_view.unattended`, off by default: a grant session runs `Auto` here instead of the device's consent mode | `MANAGE_AGENTS` and `REMOTE_CONTROL` | `MANAGE_AGENTS` alone |

The split is FR-52's (`docs/external-access.md` §1): taking a door away is any device admin's. The list lives on the
**target** because a revive keeps `_id` (`AgentDao::revive`, `crates/services/src/dao/agent.rs:335-350`,
`.claude/rules/security.md`, #3627): a list on the origin naming a target would survive that target's removal and
re-enrollment, while the target's own `field_view` is REPLACED with a new device's defaults. An origin's removal or
revive drops its id from every target's `field_view.origins` in the org, as `agent_revived` drops a revived device from
the org's tunnel policies (`crates/modules/network/src/hooks.rs:122`).

**One credential type, and no bearer at rest.** The grant is a row, never a token. Its one credential is a
`TokenType::FieldSession`, beside `EphemeralEnrollment` (`crates/services/src/auth/mod.rs:44-53`), with its own
audience, a `sub` of the issuer and a `gid` of the grant, and 15 minutes to live. The token alone grants nothing: every
use reads the grant's row. The root CLI asks for one per session it needs (`rc:grant.session` over the same control
socket) and answers it on stdout to the script that called it; it refuses to print it to a terminal. The script hands
it to the rig in the rig's environment, never in argv and never on disk, and the rig sets the `field_session` cookie
itself (HttpOnly, Secure, SameSite=Strict) before it opens the field page. There is no web mint, no public exchange
route, and no grant JWT.

| Act | Road | Gate |
|---|---|---|
| Mint | `roomler field-grant mint`, LocalAPI on the system socket only (as Part A's verb), then `rc:grant.request` on the origin's control socket | the switch; the origin live in the org with `cli_origin.field_view` set; its owner a member holding `REMOTE_CONTROL` (and `MANAGE_AGENTS` for `agent.logs`); 1 to 8 named devices, each resolved live in the org and naming this origin in its `field_view.origins`; a lifetime of at most 2 h |
| A session token | `roomler field-grant session <gid>`, then `rc:grant.session` | a live grant this origin minted, unexpired, under budget, its issuer still holding the right |
| List and revoke, from the CLI | `roomler field-grant list\|revoke` | only the grants **this origin** minted (D5) |
| List and revoke, from the web | `GET /api/tenant/{tid}/field-grant`, `DELETE …/field-grant/{gid}` | the issuer, or any `MANAGE_AGENTS` holder of the org (D5). The bit is decided before the id is read |
| The flags, from the web | `PUT …/agent/{aid}/cli-origin` (the origin's booleans), `PUT …/agent/{aid}/field-view` (the target's list and its `unattended`) | the split above, decided before the body (`.claude/rules/security.md`, gate before body) |

A mint notifies its issuer, as a device's owner-approval notice reaches a person: a grant was minted in their name, from
which origin, for which devices, until when. Each release mints its own grant for two hours and revokes it at its end
(Part C), so no standing grant needs to exist.

**Fail closed, by type and by route.** `AuthUser` (`crates/core/src/extractors/auth.rs:15`) reads the `access_token`
cookie or a bearer and calls `verify_access_token` (`:49`). That refuses any token whose type is not `Access`
(`crates/services/src/auth/mod.rs:405-411`), and the browser's `/ws` calls the same check (`crates/api/src/ws/handler.rs:154`).
A unit test already holds it for the agent service token (`auth/mod.rs:975-991`). So **no route that takes `AuthUser`
accepts a field session**, including a route added later by someone who never heard of grants.

A field session reaches one router subtree, `/api/field/*`, and one socket role, `role=field`. Each field route
resolves the grant with the `FieldViewer` extractor and then calls the **same inner function** as its user twin. No
existing handler gains a second principal, so the allowlist is the subtree and nothing else:

| Route | With a field session | The inner function it shares |
|---|---|---|
| `GET /api/field/me` | the grant: its org, devices, scopes, expiry, and the issuer's display name | — |
| `GET /api/field/agents`, `GET /api/field/agents/{aid}` | the grant's devices only, with the fields the viewer reads. An unlisted id answers as a foreign one, 404 | the agent list and row readers |
| `GET /api/field/turn/credentials?agent_id=` | TURN credentials for a listed device, charged to the grant's org, its username tagged with the grant. Without it the viewer's relayed leg cannot run (#5064's read is one) | `turn_credentials` (`crates/modules/remote/src/routes.rs:565-578`), with the org taken from the grant instead of `charge_org`'s membership read (`:586`) |
| `POST /api/field/log/browser` | the viewer's `rc.connect` records, tagged with the grant | the browser-log writer |
| `GET /api/field/agents/{aid}/logs` | only with `agent.logs`, for a listed device, while the issuer holds `MANAGE_AGENTS` | `list_for_agent` (`crates/modules/fleet/src/agent_log.rs:249`) |
| `/ws?role=field` | the field socket, below | — |
| anything else under `/api` | 401 from `AuthUser`, as for no credential at all | — |

P0 takes an inventory of every call the RC page makes. A call the field page needs and this table lacks becomes a row
here, never a second principal on a user route.

**The field socket.** `role=field` is a branch of its own in the role gate (`crates/api/src/ws/handler.rs:39-83`),
beside `agent` and `tunnel-client`. It reads the `field_session` cookie under the same origin check as the session cookie
(`:76-78`), and its upgrade does none of what makes a person's socket a person's:

| A person's socket (`ws_upgrade_user`, `handler.rs:146`, then `handle_socket`, `:272`) | The field socket |
|---|---|
| takes a seat of the person's FR-162 budget (`admit_person`, `:213-228`) | takes a seat of a budget keyed by the grant, never the person's |
| joins `ws_storage` under the user (`:327-329`) | does not: chat, presence and notifications never reach it |
| marks the user online across pods (`:333-337`) | does not |
| registers a controller under the user (`:344`) | registers a controller under the user **and the grant** |
| passes every tag to its handler | passes only `rc:*` session frames to a listed device. Every other tag is dropped, counted, and written as a `field_grant_audit` row, one per tag per socket, so a new tag is closed until it is listed |

**The hub's identity.** A controller is a party to a session by user id alone today, and rejoin and the held-session reap
match the same way. A grant socket would then be its issuer: it could drive or end the issuer's own sessions, and the
issuer's tab the grant's. So `LiveSession` (`crates/remote_control/src/session.rs:23`) and `DispatchCtx`
(`crates/modules/fleet/src/hub.rs:3606`) carry `grant_id: Option<ObjectId>`, and all three checks require it to match:

| Check | Today | With `grant_id` |
|---|---|---|
| A controller is a party to a session (`check_session_party`) | `ctx.user_id == Some(s.controller_user_id)` (`hub.rs:3702`) | and `ctx.grant_id == s.grant_id` |
| A held session's rejoin | `held_parties(…).filter(\|p\| p.controller_user_id == v.user_id)` (`crates/modules/remote/src/rejoin.rs:269`) | and the grant ids are equal |
| The held-session reap before a new request | `s.controller_user_id == controller_user_id` (`hub.rs:1879`) | and the grant ids are equal, so a person's new tab never reaps a grant session, nor a grant's request the person's |

A person's socket carries `None`, and `None == None`, so nothing changes for anyone else.

**The session's decision.** Every grant session request is decided as the issuer's own would be: the device's
allow-list, `REMOTE_CONTROL`, and FR-163's owner rule (`owner_admitted`, `access.rs:67`). Three things differ:

- **The owner shortcut does not apply.** An owner's own request runs `owner_consent_mode()`
  (`crates/modules/remote/src/controller.rs:923-927`), which is `Auto` unless the device set `prompt_owner`
  (`crates/remote_control/src/models.rs:1801-1807`). Taken by a grant, that would make every grant session to the
  issuer's own devices silent. A grant session never takes it: its mode is the device's `effective_consent_mode()`
  (`models.rs:1791`, `Prompt` when unset), and `Auto` only where the target's `field_view.unattended` is set. A device
  that asks its person still asks, and the rig cancels within 20 s of a consent panel (`docs/rc-field-rig.md` §2.2).
- **It is capped at `VIEW`.** Not `INPUT`, and not the owner branch's recording (`controller.rs:933`).
- **It never holds the org's last session slot against a person.** The org's concurrent-session cap (FR-115 P3,
  `controller.rs:161-162`) counts it, and a grant request that would take the last free slot is refused `org_cap`. A
  person's request that meets a full org holding a grant session ends that grant session first and is admitted in its
  place.

`rc:request` carries `via: field_grant` and the grant's label, so the device's session indicator and its record say
"an automated read for the issuer". An older agent must ignore the unknown field rather than fail the frame. P0 checks
that on the agent's decoder before P3 sends it.

```mermaid
sequenceDiagram
    participant R as Release script (root CLI)
    participant S as Server
    participant B as Rig browser
    participant T as Listed device
    R->>S: rc:grant.request (named devices, ttl, label)
    S->>S: origin flagged, owner a member with REMOTE_CONTROL
    S->>S: every device names this origin in field_view
    S->>S: field_grants row, field_grant_audit mint, the issuer notified
    S-->>R: the grant id
    R->>S: rc:grant.session for that grant
    S-->>R: a field session, 15 min
    R->>B: start the rig with the field session in its environment
    B->>B: set the field_session cookie itself
    B->>S: /api/field/agents and /api/field/turn/credentials
    B->>S: /ws?role=field, then rc:session.request to a listed device
    S->>S: decided for the issuer, the device's consent mode, capped at VIEW
    S->>T: rc:request via field_grant
    T-->>B: the session, DTLS between B and T
    Note over S,T: the server carries no pixels
    R->>S: rc:grant.revoke
    S->>S: the row revoked, its sessions and field sockets on this pod end
    Note over S: on any other pod, the grant pass ends them within 60 s
```

**How a grant ends.** None of it rests on `rc.access_ends`:

| Event | What happens | Where |
|---|---|---|
| A revoke, from the web, the CLI, or the release script's `finally` | the next request and the next session token are refused. Live grant sessions and field sockets end at once on the pod that took the revoke, and within one grant pass on any other | the row's `revoked_at`, the grant pass |
| Expiry (at most 2 h, D4) | the same | the row's `expires_at`. A field session's own `exp` is 15 min |
| The session budget is spent | no new session; the live ones run on | the row's `sessions_used` |
| The issuer leaves the org | the membership hook revokes their grants, as it does their enrollment keys | like `revoke_minted_by` |
| The issuer loses `REMOTE_CONTROL` (or `MANAGE_AGENTS`, for the logs) | refused at the next use. Live sessions end in the grant pass, which reads the issuer's bits again | the grant pass |
| The origin is removed, revived or quarantined, or its `cli_origin.field_view` is cleared | every grant it minted is revoked | the device hooks and the flag's route |
| A listed device is removed or revived, or its `field_view.origins` no longer names the origin | every grant naming that device is revoked | the device hooks and the flag's route |
| The switch, `ROOMLER__AUTH__FIELD_GRANTS`, goes off | every grant is refused, `/api/field/*` answers 404, `role=field` is refused, and the next grant pass ends every live grant session and closes every field socket | the kill |

**The grant pass.** Every pod runs it every 60 s, whatever `rc.access_ends` says (FR-163's re-check is not spawned with
that switch off, `access.rs:221-228`), and it reads its own switch at each tick so that turning it off ends what is
live. For each grant session and field socket the pod holds, it reads the grant's row and the issuer's bits, and ends
what no longer stands.

**`field_grant_audit`.** A new collection with a 90-day TTL. It records each mint (who, the origin, the devices, the
scopes, the expiry), each session token issued, each session (with its `remote_audit` id), each refusal with its reason,
each off-allowlist frame dropped, and each revoke, expiry or end. `remote_audit` rows of a grant's session carry
`grant_id`. A failed write is logged and never blocks, as for the other audit collections.

### Part C: the release's field read, end to end

`scripts/release-field-read.cjs` runs on a fleet host, a system install, whose daemon carries both origin flags. It
needs no password in its environment, and no person's browser:

1. `roomler update push` for the release's rows, each named. It prints each result and keeps the refusals. If the
   release names the origin itself, that push waits for step 7.
2. It reads `roomler devices --json` until each pushed row reports the version. A row whose `update_wait` reads
   `waiting` is reported with what it waits for, and not waited out; an `other_pod` row is pushed again after 60 s.
3. `roomler field-grant mint` for the devices of the RC read, with a two-hour lifetime and the release as its label.
4. For each class: `roomler field-grant session`, then one session with `ui/e2e/rc-browser-class.spec.ts`, which reads
   the field session from its environment (`RC_CLASS_FIELD_SESSION`) instead of signing in, sets the cookie itself, and
   refuses `RC_CLASS_INPUT=1` with it.
5. `scripts/rc-pair.cjs` with a field session, over `/api/field/agents/{aid}/logs`, for the lines a release names
   (#5064's packet size on a relayed session, #5039's heartbeat fields).
6. `roomler field-grant revoke`, always, in a `finally`. It prints one evidence block: versions, results, waiting rows,
   the session lines, the pair's read, and the grant's id.
7. Only then, if the release names the origin: `roomler update push` with the origin as its only target. The daemon may
   restart under it, so the run ends there.

The `ship-it` skill's after-publication step points at it.

### The invariants this design keeps

| Invariant | How |
|---|---|
| The server coordinates and never carries plaintext | a grant changes who is admitted, not the path. The session is P2P or relayed ciphertext like every other, and the TURN credentials are the same short-lived kind. A push is a control frame, and the bytes come from the release feed, verified on the device |
| `is_member(tid)` is not authorization | every target, listed device and origin is resolved **live** within the org. A foreign id 404s. The principal's bits are read at each use, never carried in a token |
| One daemon per enrolled machine | both legs ride the origin's one `roomlerd` and its control socket. The rig is a browser process, not a node. There is no release agent and no second install |
| `EXEC_DEVICE`, `SSH_DEVICE`, `RECORD_REMOTE_SCREEN` stay out of managed roles below `ADMINISTRATOR` | untouched. A grant's ceiling is `VIEW`: no input, no recording, no files, no exec and no SSH, whatever the issuer holds |
| The additive reconcile (`docs/permissions.md` §3) | **no permission bit is added.** A new bit would ride `stored \| definition` into every org's managed roles at the next boot, and removing it again would revoke nothing. The new rights are device flags, set per device, and a grant row, minted per release |
| `Some([])` means deny, `None` means no policy | there is no "every device" or "every origin" value. A target's empty `field_view.origins` admits no origin, and so does an absent one. A CLI push names its targets |
| A removed thing answers nothing | the live readers everywhere: a removed origin, target or listed device acts and answers as absent. A removal or revive on either side revokes the grants that name it, since a revive keeps `_id` |
| A gated write decides its gate before its body | every new write takes `Result<Json<T>, JsonRejection>` after its gate, under `gate_before_body` |
| A hub party is who it is | a grant session is the issuer's for authorization and the grant's for identity: `grant_id` in `LiveSession` and `DispatchCtx`, matched by every party check |

### Alternatives weighed

| For | Alternative | Why not |
|---|---|---|
| The push | **a scoped service key**: a bearer that calls the HTTP route from a script or CI | a standing secret off any device. Whoever holds the file pushes the fleet from anywhere until someone remembers to revoke it. The CLI leg's credential is the origin's own agent token, status-checked on every use (`AuthAgent`, `.claude/rules/security.md`), and the act needs root on a flagged host |
| The push | **an admin's sign-in in a script**, which is what the deleted script did | an irrevocable session with every right that admin holds, and nothing in the repository |
| The push | **`roomler exec` running the target's own updater** | needs `EXEC_DEVICE` and exec on every target, a root shell for a narrower act. It reaches no device with exec off, and on a Mac the ask forces over both halves |
| The viewer | **a test account's password** in the rig's key file | the problem itself: a password against production, and an irrevocable session with every right of the account |
| The viewer | **two tokens: a long grant JWT, exchanged on a public route for a session** (this spec before r1) | a bearer at rest between releases, a public route to defend, and a web mint to gate. Minting over the control socket needs none of them |
| The viewer | **the device list on the origin** (this spec before r1) | a revive keeps `_id`, so a list naming a target survives that target's re-enrollment. The target naming its origins is reset by the revive |
| The viewer | **the field connection on the person's socket path**, or as a second principal on the user routes (this spec before r1) | the socket would join chat and presence under the person, take the person's FR-162 seat, and be the person in the hub. A route with two principals makes the allowlist every handler's to keep |
| The viewer | **a viewer inside the daemon**, device to device over the overlay | it reads the wrong thing. A release's RC reads are the browser's: its SCTP packet size and the web app's paint path. It would also put a controller into a SYSTEM/root process on every host, a host-to-host road for any compromise |
| The viewer | **FR-52's external access** | a password again (the device's), a signed-in account, and a consent prompt meant for outsiders |
| The viewer | **a service principal** with a role of its own (D1) | a new kind of member whose bits would be a role's, and a managed one would ride the additive reconcile |
| Both | **general personal access tokens** for the whole API | the long-term shape may be scoped tokens for every route, but the first one should be the narrowest. A grant is type-distinct, decided by its row, audited and bounded, so a later general kind can take the same shape (out of scope) |

## Phases

The server phases ship before the agent phases that use them. Each phase's PR adds a `## Step log` row to #5082. Part A
(P1 with P2) is the first build: a server roll and a new agent on the origin only.

```mermaid
flowchart LR
    P0["P0: the spec, r1, the RED, the open items"] --> A["P1 + P2: Part A<br/>a server roll, a new agent on the origin"]
    A --> RA["Part A's field read<br/>AC1 to AC3"]
    F2C["FR-156 P2c<br/>a Mac waits for live work"] --> MAC["a Mac pushed from the CLI<br/>D3 decided then"]
    RA --> MAC
    P0 --> P3["P3: Part B on the server"]
    P3 --> P4["P4: the CLI road"]
    P4 --> P5["P5: the field page, the rig"]
    P5 --> P6["P6: the script"]
    RA --> P8["P8: a release's read<br/>AC4 to AC6"]
    P6 --> P8
    P8 --> CLOSE["close, with P7's docs"]
    P7["P7: the docs"] --> CLOSE
```

| Phase | What | Kill switch | Status |
|---|---|---|---|
| P0 | This spec, the registry row and #5082; review r1 folded in. Then AC1's RED, and the open items under [Review r1](#not-verified-by-the-review-carried-open): the RC page's call inventory, the agent decoder's tolerance of `via`, production's `rc.update_wait` and its `update-wait` devices, FR-156 P2b and P3's field status, the hello's install context | — | done 2026-12-19: AC1's RED and the five open items read ([below](#not-verified-by-the-review-carried-open), [field log](#field-log)) |
| P1 | `update_audit`, written by both web routes, and its read route. Built with P2 | `ROOMLER__RC__UPDATE_AUDIT` (on; off writes no row) | built and live with P2 (0.4.251); its web rows read 2026-12-20, see the [field log](#field-log) |
| P2 | Part A: `cli_origin.update_push` with `PUT …/agent/{aid}/cli-origin` and the device page's switch and system-install warning; `rc:update.request` / `rc:update.response`; the server leg with its gates, `pin_unordered`, `self_not_alone`, the row before the send and `not_delivered`; the LocalAPI verb on `person_may`'s refused side; `roomler update push`; the `update_wait` word in `roomler devices --json` | `ROOMLER__RC__UPDATE_REQUEST` (off by default); the origin flag (off by default) | built and live (0.4.251); field read 2026-12-20, see the [field log](#field-log) ([fleet-rpc.md](../fleet-rpc.md#the-update-leg-roomler-update-push-fr-168)) |
| P3 | Part B on the server: `TokenType::FieldSession`; `field_grants`; `rc:grant.request`, `rc:grant.session`, `rc:grant.revoke`; `cli_origin.field_view` and the target's `field_view` with their routes; the web list and revoke; the `/api/field/*` subtree over shared inner functions, TURN included; `role=field` with its own budget and frame filter; `grant_id` in the hub; the consent rule, the `VIEW` ceiling and the session-slot rule; the grant pass; `field_grant_audit`; the membership and device hooks; the mint's notice | `ROOMLER__AUTH__FIELD_GRANTS` (off by default; off also ends live grant sessions) | not started |
| P4 | The agent and the CLI: `roomler field-grant mint\|session\|list\|revoke` | P3's switch; the device flags (off and empty by default) | not started |
| P5 | The web app's field page, which mounts the RC page's viewer component and composable (`ui/src/views/remote/RemoteControl.vue`, `ui/src/composables/useRemoteControl.ts`) over `/api/field/*`. The rig: `RC_CLASS_FIELD_SESSION`, the cookie it sets, `RC_CLASS_INPUT` refused with it, `rc-pair.cjs` over the field route, and D7's refusal | the environment: unset keeps today's sign-in | not started |
| P6 | `scripts/release-field-read.cjs` and the `ship-it` skill's step | — | not started |
| P7 | Docs: a new `docs/release-field-verification.md`; `docs/fleet-rpc.md` (the update leg beside exec's), `docs/rc-field-rig.md` (the field session), `docs/security-baseline.md` and `.claude/rules/security.md` (the new credential kind, the target-names-its-origins rule, `grant_id` in the hub), `docs/permissions.md` §6 (why there is no bit); a `docs/README.md` row | — | not started |
| P8 | The field verification on a release (AC4 to AC6) | — | not started |

**Dependencies outside this FR.** FR-156 P2c, for any Mac in Part A (D3). FR-156 P3, for the notice in AC3's deadline
branch.

## Acceptance criteria

- [x] AC1, reworded at the cut to Part A: FAILING first. Before P2's server half was switched on, no push went out
      from the release host. **Read 2026-12-20 21:15:59Z** on `hosted-20261220-1cd2b06` with the 0.4.251 CLI: `refused
      (disabled)`, exit 1 ([field log](#field-log)). Before #5086 the verb did not exist.
      *As first written it also asked for the same of the viewer rig, which belonged to Part B.*
- [x] AC2: Part A pushes, field-verified from the release host, with the origin flagged and `rc.update_request` on.
      An idle Linux device and an idle Windows device each answer `delivered: true` and `waits: true`, then report the
      pushed version. An origin without the flag is refused `origin_not_allowed`, and a device id from another org is
      `not_found`. Each attempt is one `update_audit` row per target, refusals included (a request refused as a whole:
      one row naming it), and a push from the web route writes one too.
- [x] AC3: no CLI push cuts live work by surprise. A Windows device with a live RC session reads `waiting` in
      `roomler devices --json`, and installs when the session ends. A Mac is refused `would_cut`, with no
      `rc:agent.update` in its log. A downgrade pin and an unparseable pin are each refused, with no way to force them.
      The deadline branch (live work still there at 7 h, then FR-156 P3's notice and the install) cannot be
      field-verified as written: it takes 7 h, and its notice is FR-156 P3's. It is held by FR-156's own evidence for
      the deadline and by an integration cell that runs the leg's wait with a deadline of seconds.
- AC2 and AC3, field-verified on 2026-12-21 at agent 0.4.252 ([field log](#field-log)): the release-host pushes of an
  idle Linux device, an idle Windows device and a Windows device with a live RC session, and a Mac's `would_cut` with
  its own log read; the clauses read on 2026-12-20 stand.
- [ ] *(cut by the operator on 2026-12-23, not met)* AC4: a grant minted from the root CLI opens one view-only RC session from a headless browser on the release host
      to a listed device whose `field_view` names that origin. The rig's session line reads rank one with its
      `painted_by`, `rc-pair.cjs` reads the device's lines over `/api/field/`, the device's `remote_audit` row names the
      grant, and the issuer received the mint's notice. A tab of the issuer's own, open at the same time, neither sees
      nor ends the grant's session.
      **Cut 2026-12-23.** Part B was not built.
- [ ] *(cut by the operator on 2026-12-23, not met)* AC5: the grant refuses everything outside it, each read on production with its refusal: an unlisted device and a
      foreign one (404); a device whose `field_view` does not name the origin (refused at the mint); a route outside
      `/api/field/*` (401); input, clipboard, files and recording; a WS frame whose tag is off the allowlist (dropped,
      one `field_grant_audit` row); a session token after a revoke, after expiry and after the session budget; a
      session after the issuer loses `REMOTE_CONTROL`; a grant whose listed device was removed. After a revoke, a live
      session ends at once on the pod that took the revoke. The other-pod path cannot be field-verified as written:
      tenant affinity puts the revoke and the session on one pod. It is held by an integration cell with two pods'
      hubs, which also runs the grant pass with `rc.access_ends` off.
      **Cut 2026-12-23.** Part B was not built.
- [ ] *(cut by the operator on 2026-12-23, not met)* AC6: a release's field verification runs end to end with `scripts/release-field-read.cjs` on a release version,
      with no password in its environment and no person's browser connected: the push, the versions and the waiting
      rows, one RC read, the lines the release names, the revoke. Recorded as `## Result — field-verified on <version>`
      on #5082.
      **Cut 2026-12-23.** Part C was not built. The push and the versions are read from the release host; the RC read
      is a person's browser.
- [x] AC7, reworded at the cut to Part A: no permission bit is added, and
      `no_managed_role_below_administrator_seeds_a_root_shell` (`crates/db/src/models/role.rs:422`) is unchanged and green
      in CI.
      *The rest of it was about the field session's tokens, which were not built.*
- [x] AC8: Docs, for Part A: [`docs/fleet-rpc.md`](../fleet-rpc.md), "The update leg: `roomler update push`", with its
      sequence, its gates and its audit, linked from `docs/README.md`.
      *`docs/release-field-verification.md` was Part C's and was not written.*

## Review r1 (2026-12-19)

An architecture review read this spec at master `dc766e3748`. **Verdict: sound with changes.** Part A is the right
shape. Part B was right in idea, but as written it gave root on a flagged host a silent screen view it lacks today, and
left the session's identity in the hub undefined. Every finding below is folded into the design above.

### Must change

| # | Finding | What the spec says now |
|---|---|---|
| 1 | A grant connection would be its issuer in the hub: a controller is a party by user id alone (`hub.rs:3702`), and rejoin (`rejoin.rs:269`) and the held-session reap (`hub.rs:1879`) match the same way | `LiveSession` and `DispatchCtx` carry `grant_id`, all three checks match it, and `override_reason` is stripped server-side (Part B, the hub's identity) |
| 2 | The field socket would ride `handle_socket`: `ws_storage` under the user, online, a controller under the user (`handler.rs:328-344`), and the person's FR-162 seat | `role=field` is a branch of the role gate (`handler.rs:39-83`), budgeted and registered under the grant (Part B, the field socket) |
| 3 | The owner shortcut makes grant sessions silent: an owner gets `Auto` (`controller.rs:923-927`, `models.rs:1801`) | a grant session never takes `owner_consent_mode()`; it is `Auto` only by the target's `field_view.unattended`. The claim "adds no right" is dropped and the gain stated (Goal) |
| 4 | The device opt-in was a list on the origin, which a target's revive (it keeps `_id`, #3627) would survive | the origin carries a boolean and the target names its origins; removal or revive on either side revokes the grants naming it |
| 5 | CLI-minted grants carried `rc.input`, which the rig never sends | view-only in v1, `rc.input` dropped |
| 6 | A second principal on existing handlers | field-only routes under `/api/field/*` calling shared inner functions: the allowlist is one subtree |
| 7 | No TURN credentials (`GET /api/turn/credentials` is `AuthUser`, `routes.rs:565-578`), so the relayed read (#5064) could not run | `GET /api/field/turn/credentials`, charged to the grant's org and tagged with the grant |
| 8 | The pin let through a tag `release_ord` cannot order (`pin_downgrade` answers `None`, `agent.rs:2358-2366`) | `pin_unordered`; a Linux package can downgrade |
| 9 | Revocation rested on `rc.access_ends` (its re-check is not spawned with it off, `access.rs:224-228`) | the grant's own end and its own pass, which also closes field sockets; the kill switch ends live grant sessions |

### Should change, all adopted

| Finding | Where it went |
|---|---|
| One token type, minted only over the origin's control socket; the CLI returns a short field session and the rig sets the cookie; no `TokenType::FieldGrant`, no public exchange route, no web mint, no bearer at rest. The web keeps list, revoke and the policy switches | Part B, one credential type |
| Part A does not help a Mac until FR-156 P2c, and on macOS a pin is ignored (`updater.rs:5299-5307`) | Goal; D3; the phase graph |
| AC3's notice is FR-156 P3 | AC3; dependencies |
| A push that targets the origin itself | `self_not_alone`; Part C step 7 |
| `delivered: false` must tell offline from another pod (`hub.rs:3528` is same-pod); the `update_wait` word in `roomler devices --json` | the result's `not_delivered`; waiting is reported |
| Explicit targets only; no "every device" form | Part A's target gate |
| The CLI road's `update_audit` row before the send; off-allowlist frame drops as `field_grant_audit` rows; notify the principal on a CLI mint | Part A's record gate; the field socket; the mint's notice |
| Origin flags mean something only on a system install | Goal; the device page's warning; P7 |
| The LocalAPI anchor | Part A's first gate (below) |
| A grant session never holds the org's last session slot against a person | Part B, the session's decision |
| CLI list and revoke reach only grants this origin minted | Part B's roads; D5 |
| The field page mounts the same viewer component and composable as the RC page | P5 |
| Rename `OriginPolicy` (`crates/core/src/origin.rs:24` has one) | `cli_origin` |

### The anchors, checked

Every anchor the review cites was read at `dc766e3748`, and every one of this spec's own, which moved its pin from
`b96ca6577` (no file under an anchor changed between the two). All hold, with one fix and two refinements:

- **The session bits.** The spec cited `permissions.rs:18-29` for clipboard to privacy mode; `PRIVACY` is at `:30`
  (`:29` ends its comment), and `INPUT`, now refused too, at `:17`. It reads `:17-30`.

- **The LocalAPI gate.** The spec cited `crates/localapi/src/lib.rs:4480-4485` as the caller's bar; that is
  `ExecRemote`'s async dispatch arm. The review pointed at the exhaustive lists near `:4004` and `:4233`. Of those,
  `:4004` is the gate: `person_may` (`:3903`) answers `false` for `ExecRemote`. `:4233` is `handle`'s exhaustiveness arm
  for async verbs, which a new verb must also join, but which gates nothing. Part A cites all three for what each is.
- **Which daemons drop a pin.** Beside the Mac (`updater.rs:5299-5307`), a Linux per-user daemon whose root helper is
  enabled forwards the push the same way and drops the pin too (`:5310-5316`, `forward_triggers`'s note at
  `:5256-5257`). The downgrade risk `pin_unordered` closes is a daemon that installs in process.

### Decisions, as ruled

Each is **ruled by main under the operator's instruction of 2026-12-19 (proceed on the recommendation); the operator may
overrule.**

| D | Question | Ruling | Status |
|---|---|---|---|
| D1 | The grant's principal | the **issuer** for every authorization decision, the **grant** for identity in the hub (`grant_id`, must-change 1 to 3). No service principal | ruled by main (2026-12-19); the operator may overrule |
| D2 | The CLI push's deadline | as proposed: a fixed 7 h, the periodic budget, and no `--deadline` | ruled by main (2026-12-19); the operator may overrule |
| D3 | `UpdatePushPolicy.may_cut`, a per-device override for a device that cannot wait | **deferred.** FR-156 P2c is sequenced instead. Decided after Part A's field read shows which rows stay blocked | ruled by main (2026-12-19); the operator may overrule |
| D4 | The grant's bounds | 1 to 8 devices, 10 sessions, a 15-minute session token. A CLI mint lives at most 2 h (2 h by default), not 24 h | ruled by main (2026-12-19); the operator may overrule |
| D5 | Who may list and revoke | as proposed (the issuer, and any `MANAGE_AGENTS` holder of the org, from the web), and the CLI's list and revoke reach only the grants its own origin minted | ruled by main (2026-12-19); the operator may overrule |
| D6 | The CLI road to mint | build it, as the **only** mint road in v1. No web mint | ruled by main (2026-12-19); the operator may overrule |
| D7 | The rig's password sign-in | as proposed: once AC6 holds, the rig retires its password sign-in against production, and keeps it for a lab server | ruled by main (2026-12-19); the operator may overrule |
| D8 | The web route's push | as proposed: not changed here; FR-156 owns its arm. P1's `update_audit` rows on the web routes stay in | ruled by main (2026-12-19); the operator may overrule |

### Not verified by the review, carried open

| Item | Why it matters | Read in | P0's read (2026-12-19) |
|---|---|---|---|
| Production's `rc.update_wait` state, and which devices advertise `update-wait` | with the switch off, every CLI push is `would_cut` (Part A's OS table) | P0, before P2's field read | **On**: `/api/capabilities` answers `features.update_wait: true`. Which devices advertise the verb is not readable from a device: `roomler devices --json` carries no caps (P2 adds the `update_wait` word for a flagged origin, not the verb list). From the code (`agents/roomlerd/src/updater.rs:4901` `update_wait_verb`, `:4924`), a primary enrollment on 0.4.243 or later advertises it on Windows and on a Linux system install, with auto-update on and `ROOMLERD_UPDATE_DEADLINE` not 0; a Mac and a per-user Linux daemon do not. Of 25 rows the release host lists, 17 run 0.4.243 or later (9 on 0.4.250). The per-device list is read from the admin API at Part A's field read |
| FR-156 P2b and P3's field status (on master its spec reads P2b "built, in review", P2c and P3 not started) | AC2's `waits: true` needs P2b on the device; AC3's deadline branch needs P3 | P0 | P2b merged as #4779 and first shipped in agent-v0.4.243; its lab cells ran green on that version on Linux (2026-12-03) and Windows (2026-12-04). FR-156's phases row still says "built, in review" and is stale. P2b2, P2c and P3 are not built (no update notice in the daemon), so AC3's deadline branch stays as written: FR-156's evidence plus the seconds-deadline cell |
| The agent decoder's tolerance of `via` on `rc:request` | an older agent that fails the frame would refuse every grant session | P0, before P3 sends it | **Tolerant.** `ServerMsg` is internally tagged with no `deny_unknown_fields`, and the daemon decodes with `serde_json::from_str::<ServerMsg>` (`agents/roomlerd/src/signaling.rs:4156`), so an unknown `via` is ignored. Pinned by `an_rc_request_with_an_unknown_via_decodes` (`crates/remote_control/src/signaling.rs`) |
| The RC page's full route inventory beyond TURN | a call the field page needs and `/api/field/*` lacks fails the read | P0, sizing P3's subtree | From `RemoteControl.vue` and `useRemoteControl.ts` (the components they import not yet swept): `GET …/agent`, `GET …/agent/{aid}`, `GET /api/agent/latest-release`, the org's touch presets (`GET/PUT/POST/DELETE …/touch-preset`), `GET …/keep-busy-settings`, `GET …/member/me`, `GET /api/auth/me`, `GET /api/capabilities`, `GET /api/turn/credentials`, `POST …/session/{sid}/feedback`, and the `/ws` cookie socket with the `rc:session.*`, `rc:sdp.offer`, `rc:ice`, `rc:terminate`, `rc:control.*`, `rc:quality`, `rc:resolution`, `rc:keyframe`, `rc:priority`, `rc:layout.set`, `rc:display-match`, `rc:decodestat`, `rc:decode-error`, `rc:clock`, `rc:logs-fetch`, `rc:apps.*` and `rc:extauth.session` frames. P3 sweeps the imported components before it fixes the subtree |
| Whether the hello carries install context | if it does, the server can refuse an origin flag on an attended install instead of only warning | P0, deciding P2's flag route | **It does not.** `AgentCaps` has no install field. The enrollment does: `InstallInfo {method, scope}` on `Agent.install` (FR-102 P3), a self-claim refreshed only by a re-enrollment that says it. So the flag route **warns** and does not refuse: the device page shows a stronger warning when the stored scope is not `system` (`ui/src/components/admin/CliOriginDialog.vue`) |

## Open decisions

D1 to D8 are ruled above. What stays open is D3's follow-up, a `may_cut` for a device that cannot wait, decided after
Part A's field read, and the items carried from the review.

## Out of scope

- A general personal-access-token or API-key system for the whole API.
- Making user sessions revocable (`docs/known-issues.md`).
- Signing the updater's manifest (`docs/known-issues.md`).
- A viewer inside the daemon, and any device-to-device control.
- The web route's push, its `force`, and FR-156's own arms, including the Mac's (P2c).
- In v1: input from a grant, a web mint of a grant, a CLI push to "every device", and `may_cut` (D3).
- GitHub Actions holding any fleet credential. The read runs on a fleet host.
- FR-100's pinned devices: a grant session to a pinned device follows FR-100's rules when they land. No device of a
  release's read is pinned today.

## Related

[FR-2](FR-2-pin-update-downgrade-guard.md) (#770), [FR-27](FR-27-consent-surfaces-and-desktop-companion.md) (#854),
[FR-51](FR-51-ephemeral-nodes.md) (#1095), [FR-52](FR-52-cross-org-remote-access.md) (#1100),
[FR-67](FR-67-update-outcome-observability.md) (#1267),
[FR-96](FR-96-per-user-linux-installs-update-themselves.md) (#2052), [FR-100](FR-100-controller-identity.md) (#2092),
[FR-115](FR-115-pricing-reshape.md) (#2557), [FR-151](FR-151-mac-update-waits-for-live-work.md) (#4288),
[FR-156](FR-156-update-never-cuts-live-work-by-surprise.md) (#4491),
[FR-162](FR-162-socket-budget-per-identity.md) (#4686), [FR-163](FR-163-access-ends-with-membership.md) (#4835),
[FR-167](FR-167-rc-media-pipeline-finished.md) (#4958) and its L6 rig (#4989), #5039, #5064.

## Field log

- 2026-12-19 18:50Z, **AC1's RED (Part A's half)**, from the release host on production, read-only. The root CLI is
  `roomler 0.4.250`; `sudo -n roomler update push --help` exits 2 with `error: unrecognized subcommand 'update'`
  (`tip: a similar subcommand exists: 'route'`), and its top-level verbs are enroll, forward, socks5, kill, route, run,
  diagnose, self-update, status, logs, peers, devices, why, netcheck, flows, rename, config, record, keep-busy,
  restart, rc, ping, exec, ssh, proxy, diag: no repository tool pushes an update. `/api/capabilities` reads
  `update_wait: true`. `roomler devices --json` lists 25 rows, each without an `update_wait` field. Part B's half
  of AC1 (the rig without a password) is read before P3.

- 2026-12-19, the 0.4.250 release, from the cutter's record. No update could be pushed by hand. The private script that
  called the push route had been deleted with an unrelated cleanup on 2026-12-14, and the root CLI has no verb. Every
  row of the release waited for its own updater. A Mac laptop with remote execution off could be pushed only from the
  web UI.
- 2026-12-19, the same release. Its only after-publication RC reads, #5064's `sctp_packet=1188` on a relayed session
  and #5039's heartbeat fields, were **not run**, twice. The one signed-in browser they need was not connected. The L6
  rig could not stand in without a password in its environment.

### 2026-12-20: Part A's field read (AC2, AC3)

On production, server `hosted-20261220-1cd2b06`, every root CLI and daemon on 0.4.251. Times are UTC; hosts are named by
their role. In short:

- Part A's leg proven end to end from a lab origin; the release-host pushes of devices that are behind follow at
  0.4.252, from the release host.
- AC2 and AC3 stay unticked: their pushes of a device that is behind ran from a lab origin, and both say "from the
  release host".
- One RED: a bare-version pin was accepted and delivered, then dropped by the device (22:34:39Z below). Fixed by
  #5090.

| Clause | Read | Where |
|---|---|---|
| AC2(a), an idle Windows device | pushed, `delivered` and `waits`, then on the pushed version | 21:37:03Z, from a lab origin |
| AC2(a), an idle Linux device | the same | 21:56:05Z, from a lab origin |
| AC2(b), an origin without the flag | `origin_not_allowed`, exit 1 | 21:23:41Z from the release host; 21:23:43Z from a lab guest; 21:49:04Z through `roomler exec` |
| AC2(c), a device of another org | `not_found`, exit 1 | 21:26:26Z from a lab guest; 21:48:59Z from the release host |
| AC2(d), the rows | one row per target per attempt, one per request refused as a whole | 21:50Z (the release host's org), 22:39Z (the lab org) |
| AC2(e), the web road's rows | 27 `road: web` rows of an admin's web push | 21:00:17Z |
| AC3(a), a Windows device with a live RC session | `waiting`, then installed at the session's end; the word read on the server and in the target's own `roomler devices --json` | 22:18:01Z, 22:31:36Z, from a lab origin |
| AC3(b), a Mac | `would_cut`, nothing sent (its own log not read) | 21:47:56Z from the release host |
| AC3(c), a downgrade pin and an unparseable pin | `pin_downgrade`, `pin_unordered`; no option forces either | 21:27:30Z, 21:28:33Z |
| (none) | **RED**: a bare-version pin accepted, delivered, then dropped by the device | 22:31:36Z to 22:34:39Z; fixed by #5090 |

- 2026-12-20 21:00:17Z, **AC2's web clause.** An admin's web push (the fleet route, `deadline_secs` 0) to the 27
  devices of the release host's org left 27 `road: web` rows, one per target, refusals included: 26 under one push id
  (11 delivered, 9 of them `waits: true` and two Macs `false`; 15 not delivered, `offline`), and one refused
  `auto_update_off`, with no push id. After it every online device of that org read 0.4.251 except the one with
  auto-update off, so none there was behind for AC2(a) or AC3(a).
- 2026-12-20 21:15:59Z, **the failing read before the switch.** From the release host (root CLI 0.4.251),
  `roomler update push <a name nobody has>` answered `refused (disabled): the server's update push from the CLI is off
  (rc.update_request)`, exit 1. Then the switch went on: `ROOMLER__RC__UPDATE_REQUEST=true` in the deploy
  configuration and `kubectl rollout restart deploy/roomler2` at 21:19:39Z. Both new pods were ready with 0 restarts,
  the variable set in both, no WARN or ERROR line in their logs by 21:21:45Z, and the online counts were as before.
- 2026-12-20 21:23:41Z, **AC2(b) holds.** The switch on, nothing flagged. From the release host, `roomler update push
  <a name nobody has>` answered `refused (origin_not_allowed): the device you are calling from may not push updates:
  an admin turns this on in its device menu (Update push from this device)`, exit 1. A Windows lab guest naming a
  Linux lab guest at 21:23:43Z got the same. Each was a request refused as a whole, with one row. At 21:49:04Z the
  release host ran it through `roomler exec` on an unflagged Linux server of its org: `origin_not_allowed`, the exit
  status 1 mirrored.
- **The lab origin, and why.** The two lab guests, a Linux one and a Windows one, are system installs in the lab org.
  The CLI leg rides the origin daemon's primary control socket, and the server resolves every target within that
  socket's org (`crates/modules/fleet/src/update_push.rs:959-980`). So the release host cannot name a lab guest
  (`not_found`, below), and after 21:00Z no device of the release host's org was behind. The pushes of a device that
  is behind therefore ran from one lab guest, flagged for it, to the other, put back on 0.4.250.
- 2026-12-20 21:26:26Z, **AC2(c) holds.** From the Linux lab guest (flagged), the release host's device id answered
  `not_found` "no device named … in this organization", exit 1. At 21:48:59Z the release host (flagged in its own org)
  named the Linux lab guest's id: `not_found`, exit 1.
- 2026-12-20 21:27:30Z, **AC3(c) holds.** From the Linux lab guest, naming the Windows lab guest (0.4.251):
  `--pin 0.4.249` answered `pin_downgrade` "the pin 0.4.249 is older than this device's version 0.4.251: a downgrade
  is an admin's act in a browser, never the CLI's", exit 1. At 21:28:33Z `--pin 0.4.x` was refused as a whole,
  `pin_unordered`, with no result, exit 1. The target stayed on 0.4.251. `roomler update push --help` offers
  `--config`, `--pin` and `--json`: nothing forces either pin.
- **Finding: a device with auto-update off refuses a push.** Its daemon installs no trigger, so its hello says
  `update_mode: off` (`agents/roomlerd/src/updater.rs:3388-3400`), and the server refuses the push `auto_update_off`
  on both roads (`AgentCaps::update_refusal`, `crates/remote_control/src/models.rs:1497-1503`; read on the 21:00:17Z
  web push). A 0.4.250 daemon with auto-update on installs 0.4.251 at its start, so the lab put each target on 0.4.250
  with auto-update on and the install-storm marker touched just before its start (`recent_update_attempt`,
  `updater.rs:292-310`, 5 min), which skips the start's check. The same marker reads as an install in flight for
  10 min (`update_in_flight`, `UPDATE_STOP_WINDOW`, `updater.rs:461-470`), so a push inside that window waits for it:
  a lab artifact, not live work.
- 2026-12-20 21:37:03Z, **AC2(a), Windows, holds from a lab origin.** The Windows lab guest ran 0.4.250 (the published
  MSI, its signature valid; `agent starting version="0.4.250"` at 21:31:27Z). From the Linux lab guest (flagged),
  `roomler update push <the Windows lab guest> --json` answered `delivered: true`, `waits: true`, `deadline_secs`
  25200, exit 0. Its word read `waiting` ("an install of this daemon's own is in flight": the marker) until the
  marker's window ended. It went offline at 21:42:06Z and came back on 0.4.251 at 21:42:11Z, its word `done`, its
  `last_install` `SucceededVerified agent-v0.4.251`. Its `update_audit` row: `road: cli`, the origin, the request, the
  target, deadline 25200, delivered, waits.
- 2026-12-20 21:47:56Z, **AC3(b) holds on the server's side.** A Mac on 0.4.251 (`update_mode: self`, no
  `update-wait`), named from the release host (flagged), answered `would_cut` "this device does not wait for its live
  work (no update-wait): a push would cut it; it updates on its own periodic check", `delivered: false`, exit 1. A
  refused target is sent nothing (`live_work_refusal`, `update_push.rs:247-268`); the Mac's own log was not read.
- 2026-12-20 21:50Z, **AC2(d), the release host's org.** 31 rows: the 27 `road: web` rows above and 4 `road: cli`,
  one per request (the release host's three refusals above and the exec'd server's one), each refusal one row.
- 2026-12-20 21:56:05Z, **AC2(a), Linux, holds from a lab origin.** The Linux lab guest ran 0.4.250 (the published
  packages, `dpkg --verify` clean; `agent starting version="0.4.250"` at 21:44:47Z). From the Windows lab guest
  (flagged, elevated), `roomler update push <the Linux lab guest> --json` answered `delivered: true`, `waits: true`,
  `deadline_secs` 25200, exit 0. It went offline at 21:56:16Z and came back on 0.4.251 at 21:56:21Z: idle and past its
  marker's window, it installed at once.
- **Finding: the CLI's device list cannot show a device with no overlay node.** `GET /api/agent/self/devices` keeps the
  caller and the devices whose overlay node the caller's netmap carries (`crates/api/src/routes/agent_self.rs:293-300`).
  The Windows lab guest has no overlay key, so no other origin's `roomler devices --json` lists it (19 rows on the Linux
  lab guest, without it). Its `update_wait` word is readable there only by itself, so AC3(a)'s word was read twice: on
  the server for a push from another origin, and in the target's own list for a push from itself.
- 2026-12-20 22:18:01Z, **AC3(a), cell 1, holds on the server's word.** The Windows lab guest back on 0.4.250
  (22:00:43Z), with one RC session to it from a browser (its consent mode set to `auto` for the read, restored at the
  end). From the Linux lab guest, `roomler update push <the Windows lab guest> --json` answered `delivered: true`,
  `waits: true`, exit 0. Its word at 22:18:20Z: `waiting`, `waits_for: ["1 remote-control session(s)"]`, version
  0.4.251, its row still on 0.4.250. Its log: `rc:agent.update — operator-triggered self-update pin=None
  deadline_secs=25200` (22:18:01Z), then `the operator's push waits — for live work a restart would cut, until its
  deadline … busy=1 remote-control session(s)` (22:18:03Z). The session ended at about 22:20:07Z. At 22:21:04Z the
  guest logged `new release available — spawning installer`, the MSI's signature verified, and it went offline at
  22:21:07Z and came back on 0.4.251 at 22:21:12Z, its word `done`.
- **Finding: a device's `lock_on_end` locks its console when a session ends.** At 22:20:13Z the Windows lab guest
  logged `lock_on_end: the last session ended; the computer is locked` (`agents/roomlerd/src/lock_on_end.rs:451-465`):
  its own policy (`auto`) locked the console the read had found unlocked. A field read that opens and ends a session
  on such a device leaves its console locked, and unlocking it takes its password at the lock screen.
- 2026-12-20 22:31:36Z, **AC3(a), cell 2: the target's own list reads `waiting`.** The Windows lab guest (0.4.251,
  flagged) pushed itself alone, `--pin 0.4.251`, with one session live: `delivered: true`, `waits: true`, exit 0. Its
  own `roomler devices --json` at 22:31:47Z: its row `is_self: true`, version 0.4.251, `update_wait {state: waiting,
  waits_for: ["1 remote-control session(s)"]}`. The server's word was the same.
- 2026-12-20 22:34:39Z, **RED: a bare-version pin is accepted, delivered, then dropped by the device.** After cell 2's
  session ended (22:33:41Z in its log), the Windows lab guest logged `release lookup: a source could not name the
  release; asking the next tag=0.4.251 source="the update feed" next="GitHub by tag"`, then `update check skipped
  reason=pin fetch 0.4.251: the update feed: release 0.4.251 is not in the update feed …; GitHub by tag: GitHub
  returned 40…` (the line as read, cut there). Its word went `dropped` and nothing installed, while the CLI's answer and
  the `update_audit` row (22:31:37Z, pin `0.4.251`, delivered, waits) both read success. The same push with
  `--pin agent-v0.4.251` at 22:38:39Z (idle) read `done` within 11 s, `last_install` `SucceededVerified
  agent-v0.4.251`.
  - The cause: the leg's grammar accepts `(agent-)?v?N.N.N(-rc.N)?` (`crates/modules/fleet/src/update_push.rs:161-175`)
    and the pin went out as asked (`:958`). The device looks a pinned release up by that exact tag (`pin_version`,
    `agents/roomlerd/src/updater.rs:1861-1866`), and agent releases are tagged `agent-vN.N.N`. The web routes
    forwarded a pin as asked too.
  - **Fixed by #5090**: on both roads the server sends a pin in the grammar as its release tag,
    `agent-vN.N.N[-rc.N]`, decided once before the ordering checks, the row and the frame (`canonical_release_tag`;
    the web routes through `web_pin`). So `--pin 0.4.251` reaches the device as `agent-v0.4.251`, and the row says the
    same. The field read that proves it is a bare-pin push from the release host to a device that is behind, at
    0.4.252.
- 2026-12-20 22:39Z to 22:43Z, **the end state.** Both lab guests unflagged; the release host keeps its flag in its org;
  the switch stays on. Both lab guests on 0.4.251 with auto-update on; the Windows lab guest's consent policy as found,
  its console left locked (above). The lab org's `update_audit`: 9 `road: cli` rows, one per request: 4 refusals
  (`origin_not_allowed` and `pin_unordered` refused as a whole, `not_found`, `pin_downgrade`) and 5 deliveries
  (21:37:03Z, 21:56:06Z, 22:18:01Z, 22:31:37Z with pin `0.4.251`, 22:38:40Z with pin `agent-v0.4.251`).

### 2026-12-21: #5090's field read, a pinned push to a device already on it

On production, server `hosted-20261221-b019cc4` (rolled about 00:25Z), `rc.update_request` on. The origin is the release
host (root CLI and daemon 0.4.251, its org's one flagged origin); the target is a Linux server of the same org, on
0.4.251, idle, a system service. Times are UTC from the hosts' own clocks; the rows were read from production at 02:07Z.

- 00:44:49Z and 00:56:08Z, **#5090 holds, and a finding.** `roomler update push <the server> --pin 0.4.251 --json`,
  then the same with `--pin v0.4.251`: each answered `delivered: true`, `waits: true`, `deadline_secs` 25200, exit 0,
  and each `update_audit` row and each frame in the device's log carried `pin: agent-v0.4.251`. Each push also
  **installed 0.4.251 again**: the device logged `spawning installer … current=0.4.251 latest=agent-v0.4.251`
  (00:44:53Z, 00:56:09Z) and came back on 0.4.251 about 6 s later (00:44:58Z, 00:56:15Z), its word `done`.
  - The cause: a daemon takes a pinned push without the up-to-date check an unpinned push makes. `pin_version`
    (`agents/roomlerd/src/updater.rs:1861-1885`) fetches the pinned release and hands it to the installer with no
    version compare. The leg let an equal pin through on purpose (`cli_pin_refusal`,
    `crates/modules/fleet/src/update_push.rs:243-289`: "the same release is a re-install and allowed"). The live-work
    rule still held such a push; this device was idle.
  - **The operator's ruling (2026-12-21):** the server answers `up_to_date` when the pin equals the target's reported
    version, so a release script that pins the fleet restarts nobody who is current.
  - **Fixed on the CLI road by #5091**: a pin that `release_ord` orders equal to the target's reported version,
    in any spelling, is answered `up_to_date` after the pin's refusals, and no `rc:agent.update` is sent. The result
    reads `refused: up_to_date` with a reason naming the version (a 0.4.251 CLI prints it as `refused (up_to_date):`
    and exits 1, since nothing was pushed), and the row `refused_code: up_to_date`, never `pending`. The web routes keep
    FR-2's re-install and their `force`, and the daemon is unchanged. The field read that proves it is a pinned push to
    a device already on the pin, after the next server roll: `up_to_date`, and no restart in the device's log.

### 2026-12-21: #5091 on production, then AC2 and AC3 from the release host

- 11:14:24Z, **#5091 holds** (server `hosted-20261221-a5a0775`, rolled 11:11:08Z; root CLI 0.4.251). From the release
  host to an idle Linux server of its org already on 0.4.251: `--pin 0.4.251 --json` answered `refused: up_to_date`
  with no push id, exit 1; at 11:16:28Z `--pin v0.4.251` in text mode printed `refused (up_to_date): …`, exit 1. The
  device's daemon kept its pid and its journal has no update or start line; the two `update_audit` rows read
  `refused_code: up_to_date`, `delivered: false`, `pin: agent-v0.4.251`.

On production, server `hosted-20261221-a5a0775`, `rc.update_request` on and the release host the only flagged origin.
`agent-v0.4.252` was published at 14:44:25Z; every push below ran from the release host's root CLI
(`sudo -n roomler update push <device> --pin 0.4.252 --json`) to a device of its own org still on 0.4.251. Times are
the release host's clock.

| Clause | Read | When |
|---|---|---|
| AC2(a), an idle Linux device | `delivered: true`, `waits: true`, `deadline_secs` 25200; online on 0.4.252 10 s later, `update_wait` `done` | 14:46:11Z |
| AC2(a), an idle Windows device | `delivered: true`, `waits: true` (its `update_audit` row; the CLI's printed answer was lost to a local timeout of the caller); then 0.4.252, `update_wait` `done` | 14:47:27Z |
| AC2(d), the rows | 3 rows, one per target per attempt: `road: cli`, the release host as origin, `pin: agent-v0.4.252` (the release tag, #5090), `delivered: true`, `waits: true` | read 15:16Z |
| AC3(a), a Windows device with a live RC session | a session opened from a browser and painting; the push answered `delivered: true`, `waits: true`; 20 s later `roomler devices --json` read `update_wait: {state: waiting, waits_for: ["1 remote-control session(s)"], version: 0.4.252}`. The session ended at about 15:07:45Z; by 15:13:02Z the device read 0.4.252, `update_wait` `done` | 15:07:11Z |
| AC3(b), a Mac | `refused: would_cut`, `delivered: false`, exit 1; it stayed on 0.4.251 for the 170 s watched. Its own log (the root daemon's `roomlerd.log.2026-12-21`, read at 15:25:47Z): no `agent.update` line | 15:19:42Z |

- The clauses read on 2026-12-20 stand: AC2(b), AC2(c), the row of a request refused as a whole, AC2(e), AC3(c).
  AC3's deadline branch is held as the AC says: FR-156's evidence, the cells
  `a_push_at_its_deadline_installs_with_the_warning` and `a_push_deadline_runs_on_the_host_clock`
  (`agents/roomlerd/src/updater.rs`), and the server half in `crates/tests/src/push_deadline_tests.rs`.
- A read, not a finding: the Mac's own update helper deferred its periodic install at 15:11:33Z with
  `busy=1 SSH connection(s)`, `next_check_secs=3600`, as FR-156 P2c designs it.
- AC2 and AC3 ticked on #5082 (15:2xZ).
