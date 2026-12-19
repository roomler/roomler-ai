# FR-168: A release is field-verified from the repository's own tools — an update push from the root CLI, and a revocable viewer grant in place of a person's browser

**Issue:** [#5082](https://github.com/roomler/roomler-ai/issues/5082) · **Status:** claimed 2026-12-19, from the 0.4.250
release's field verification. Nothing is built. D1 to D8 are open, each with a proposal.

**Anchors:** master `b96ca6577` (2026-12-19). Every `file:line` below reads at that commit.

## Goal

A release's field verification runs end to end from the repository's own tools, with credentials that are scoped,
revocable and audited. No step depends on a private script, and none depends on one person's signed-in browser being
connected.

Two steps of it rest outside the repository today. The first is pushing an update to a device by hand. The second is
the remote-control read made after a release is published. This FR gives each a road inside the repository, and adds
no right that someone does not already hold.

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
lines. It signs in the way a person does:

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
| `roomler exec`'s CLI leg (`handle_agent_exec_request`, `crates/modules/fleet/src/socket.rs:1392-1408`) | a root CLI acting through its daemon's authenticated control socket. The principal is the origin's owner, and `can_originate` must be set on the origin (`crates/modules/fleet/src/agent_exec.rs:340-346`) | it runs commands. Using it to run a target's updater needs `EXEC_DEVICE` and exec on the target, which is a root shell for a narrower act, and it reaches no device with exec off |
| FR-51's ephemeral enrollment keys (`TokenType::EphemeralEnrollment`, `crates/services/src/auth/mod.rs:53`) | a token type with its own audience, whose row decides on every use, minted for an issuer whose right is re-checked (`issuer_may_enroll`, `crates/modules/fleet/src/agent.rs:164`), revoked with the issuer's membership (`revoke_minted_by`, `crates/services/src/dao/enrollment_key.rs:184`) | it enrolls. It is the **pattern** the viewer credential below follows |
| FR-52's external access (`docs/external-access.md`) | a session for someone outside the org, on a connect code and a password the device holds | a password again, a signed-in account, and a consent prompt titled "from OUTSIDE your organization" |
| FR-163's re-check (`crates/modules/remote/src/access.rs:149`, `:224`) | every live session decided again within `rc.access_recheck_secs` (60 s) on every pod | the place where a revoked viewer credential's sessions end |

## Design

### The shape

```mermaid
flowchart LR
    subgraph host["A fleet host (one roomlerd, as everywhere)"]
        direction TB
        SCRIPT["scripts/release-field-read.cjs"]
        CLI["roomler (root CLI)"]
        D["roomlerd<br/>its control socket, its agent token"]
        RIG["the L6 rig<br/>headless browser, the real web app"]
    end
    subgraph server["The server (coordinates, never carries plaintext)"]
        direction TB
        UPD["the push<br/>rc:update.request leg, beside the web route"]
        GR["field grants<br/>mint, exchange, revoke"]
        AUD["update_audit<br/>field_grant_audit, remote_audit"]
    end
    T["the release's devices"]
    SCRIPT -->|"update push, field-grant mint and revoke"| CLI
    CLI -->|"LocalAPI"| D
    D -->|"rc:update.request, rc:grant.request"| UPD
    D --> GR
    UPD -->|"rc:agent.update with a deadline"| T
    SCRIPT -->|"the grant, from a 0600 file"| RIG
    RIG -->|"field session: the RC page, the logs read"| GR
    RIG <-->|"the session, P2P or relayed ciphertext"| T
    UPD --> AUD
    GR --> AUD
```

Three parts. A and B each close one gap, and C runs both end to end.

### Part A: `roomler update push`, the CLI leg of the existing push

The CLI asks its own daemon, and the daemon asks the server over its own control socket. This is the shape of
`roomler exec`'s leg, so the CLI holds no user credential of its own.

```mermaid
sequenceDiagram
    participant C as roomler (root CLI)
    participant D as roomlerd on the origin
    participant S as Server (fleet)
    participant T as Target roomlerd
    C->>D: LocalAPI UpdatePush (targets, pin)
    D->>S: rc:update.request over its control socket
    S->>S: the switch, then the origin live in this org
    S->>S: the origin owner is a member and holds MANAGE_AGENTS
    S->>S: the origin's OriginPolicy.update is set
    loop each target
        S->>S: resolved live in this org, else not_found
        S->>S: pin guard with no force, FR-67 P7, the live-work rule
        alt the push will wait
            S->>T: rc:agent.update with deadline 7 h and a push_id
        else it would cut
            Note over S: refused would_cut, nothing sent
        end
        S->>S: one update_audit row
    end
    S-->>D: rc:update.response, one result a target
    D-->>C: the results, exit status non-zero on any refusal
```

| Gate | Rule | Why |
|---|---|---|
| The caller of the LocalAPI verb | the same bar as `Request::ExecRemote` (`crates/localapi/src/lib.rs:4480-4485`): root, SYSTEM or the daemon's own administrators | the verb acts with the origin owner's right, so a person on the host must not borrow it |
| The server switch | `rc.update_request` (`ROOMLER__RC__UPDATE_REQUEST`), off by default. Off answers `disabled` | a kill without a roll of the fleet |
| The principal | the origin device's `owner_user_id`, read from its **live** row in the socket's own org, never from the wire. A removed origin has no principal | `EXEC_DEVICE` is decided against a real person the same way (`socket.rs:1396-1406`) |
| The right | `MANAGE_AGENTS` for that person in that org, read at each use. FR-163's rule applies: an owner who is no longer a member is no principal | the right the web route asks. **No new bit** |
| The origin | `Agent.origin_policy.update`, a new device flag, off by default. Only a `MANAGE_AGENTS` holder sets it, through `PUT …/agent/{aid}/origin-policy`, which decides its gate before it reads the body or the id | without it, one compromised laptop of an admin's could push the admin's whole fleet. `can_originate` guards exec the same way |
| Each target | resolved **live** within the socket's org, by hex id or exact name as `resolve_exec_target` resolves (`docs/fleet-rpc.md`, CLI). A foreign id is `not_found` | `is_member` is not authorization |
| The pin | FR-2's guard, `pin_refusal`, with **no `force`**. The leg has no way to ask for a downgrade | a downgrade stays an admin's act in a browser |
| The device's word | FR-67 P7's `device_refusal` | as the web route |
| **The live-work rule** | the push goes only if it will wait: `rc.update_wait` is on **and** the target advertises `update-wait` (`RpcCap::UpdateWait`, `crates/remote_control/src/models.rs:1291`, matched by equality). Its deadline is the periodic budget, 7 × 3600 s, never shorter (D2). Otherwise the target is refused `would_cut` and nothing is sent, unless that device's `UpdatePushPolicy.may_cut` is set (D3) | below |
| The record | one `update_audit` row per target per attempt, refusals included | below |
| The rate | one request per origin per 60 s, at most 1,000 targets (the bulk route's page) | the agents' own 5-min install-storm cooldown stays the fleet's guard |

**Why the live-work rule is the whole safety of Part A.** A push today does different things to live work on each OS:

| Device | What a push does today | What the CLI leg does |
|---|---|---|
| Windows, a Linux system install, advertising `update-wait` (FR-156 P2b) | waits for live work up to the push's deadline, then FR-156's notice and the install. With nothing live, it installs at once | pushes, with the 7 h deadline. That is the periodic budget, so a CLI push is never harsher than the device's own updater, only sooner when the device is idle |
| An older agent, or `ROOMLERD_UPDATE_DEADLINE=0` (no `update-wait`) | installs at once, over everything | refuses `would_cut` |
| `rc.update_wait` off on the server | every push carries `deadline_secs: 0` (`push_deadline`, `agent.rs:2469-2476`) | refuses `would_cut` for every target |
| A Mac | the daemon forwards the push to the root helper's wake file (`forward_triggers_to`, `agents/roomlerd/src/updater.rs:5278`), and a push the root half recorded **forces over both halves** (`docs/installation.md`, "macOS: the root update helper's gate (FR-151)"). No Mac advertises `update-wait` until FR-156 P2c | refuses `would_cut`. A Mac is never pushed from the CLI behind its person's back. Its `may_cut`, set on purpose for a lab Mac nobody uses, is the policy that says otherwise |

**What Part A does not change.** The web routes keep `force` and their own deadline, and FR-156 owns their arm (D8).
P1 makes them write `update_audit` rows too, so both roads leave the same record.

**`update_audit`.** A new collection with a 90-day TTL, like `exec_audit`. It holds one row per target per attempt:

| Field | What it holds |
|---|---|
| `road` | `web` or `cli` |
| `caller` | the user the push acts for |
| `origin_agent_id` | the CLI leg's origin |
| `target` | the target device |
| `pin` | the pinned release, if any |
| `deadline_secs` | the push's deadline |
| `push_id` | the push's id |
| `delivered` | whether a live socket of the device got the frame |
| `waits` | whether the device waits for live work |
| `refused_code` | why the target was refused, when it was |

`push_id` joins it to FR-67's outcome. Reading it needs `MANAGE_AGENTS`. A failed write is logged and the push goes on,
as for every other audit collection (`docs/permissions.md` §3's table).

### Part B: the field grant, a viewer credential for the rig

A **field grant** is a credential an issuer mints for an automated read. It is scoped to one org and a short list of
devices, it lives hours, it opens remote-control sessions to those devices with the view ceiling, and its row decides
on every use. It acts **for its issuer and only narrows them**. It gives no right the issuer does not hold, and it
ends when the issuer's right ends.

| A grant may | A grant may not |
|---|---|
| open a remote-control session to a listed device, decided for the issuer by `resolve_session_authz` (`crates/modules/remote/src/controller.rs:799`, with `REMOTE_CONTROL` at `:1011`), under the device's own consent mode | reach a device not on its list, or one outside its org: both 404 |
| view (`Permissions::VIEW`, `crates/remote_control/src/permissions.rs:16`), and send input with the `rc.input` scope | clipboard, files, audio, recording or privacy mode (`permissions.rs:18-29`), whatever the issuer may |
| read a listed device's row (online, build) | break-glass: a forced session is an `ADMINISTRATOR`'s act in a browser |
| read a listed device's lines with the `agent.logs` scope, while the issuer holds `MANAGE_AGENTS` | exec, SSH, tunnels, the overlay, file transfer, chat, any write to settings, roles, members, policies or devices, an update push |
| post the viewer's own records (`POST /api/log/browser`) | any route not on the allowlist below |

**Two tokens, and why.** The grant itself is a JWT of a new type, `TokenType::FieldGrant`, with its own audience, beside
`EphemeralEnrollment` (`crates/services/src/auth/mod.rs:44-53`). Its `jti` is the `field_grants` row, as an FR-51 key's
is: the JWT alone grants nothing. It is shown once at its mint, and it goes to **one** route: `POST /api/field-grant/session`.
That route answers a `TokenType::FieldSession` of 15 minutes, as an HttpOnly, Secure, SameSite=Strict cookie named
`field_session` and as a bearer. The page and its scripts hold only the short token. The grant stays in the rig's
process, read from a 0600 file, never from argv, never printed.

**Fail closed, by type.** `AuthUser` (`crates/core/src/extractors/auth.rs:15`) reads the `access_token` cookie or a
bearer and calls `verify_access_token` (`:49`). That refuses any token whose type is not `Access`
(`crates/services/src/auth/mod.rs:405-411`), and the browser's `/ws` calls the same check. A unit test already holds
it for the agent service token (`:975-991`). So **no route that takes
`AuthUser` accepts a field token**, including a route added later by someone who never heard of grants. A grant reaches
only the handlers that name the new extractor, `FieldViewer`:

| Surface | With a field session |
|---|---|
| `GET /api/field-grant/me` | the grant: its org, devices, scopes, expiry, and the issuer's display name |
| `GET /api/tenant/{tid}/agent`, `GET …/agent/{aid}` | the grant's devices only. An unlisted id answers as a foreign one, 404 |
| `/ws` (`crates/api/src/ws/handler.rs:154`) | the connection is marked as the grant's. Only remote-control session frames to a listed device pass. Every other tag is dropped and counted, so a new tag is closed until it is listed |
| `POST /api/log/browser` | the viewer's `rc.connect` records, tagged with the grant |
| `GET …/agent/{aid}/logs` | only with `agent.logs`, for a listed device, while the issuer holds `MANAGE_AGENTS` |
| anything else | 401 from `AuthUser`, as for no credential at all |

**The session.** Every session request is decided as the issuer's own would be: the device's allow-list,
`REMOTE_CONTROL`, FR-163's owner rule (`owner_admitted`, `access.rs:67`) and the consent mode the issuer's request runs
under (`consent_mode_for`, `access.rs:105`). Then it is **capped** at the grant's ceiling: `VIEW`, plus `INPUT` with
`rc.input`. It is never forced, and it counts in the org's session cap. A device that asks its person still asks; the
rig cancels within 20 s of a consent panel (`docs/rc-field-rig.md` §2.2). `rc:request` carries `via: field_grant` and the
grant's label, so the device's session indicator and its record say "an automated read for the issuer". An older agent
must ignore the unknown field rather than fail the frame. P0 checks that on the agent's decoder before P3 sends it.

```mermaid
sequenceDiagram
    participant R as Release script (root CLI)
    participant S as Server
    participant B as Rig browser
    participant T as Listed device
    R->>S: rc:grant.request (devices, scopes, ttl, label)
    S->>S: origin owner is a member with REMOTE_CONTROL
    S->>S: every device is in the origin's field_grant list
    S->>S: field_grants row, field_grant_audit mint
    S-->>R: the grant, once, to a 0600 file
    R->>B: start the rig with the grant file
    B->>S: POST /api/field-grant/session with the grant
    S->>S: the row is live, unexpired, under budget, the issuer still holds the right
    S-->>B: field_session cookie, 15 min
    B->>S: the RC page, Connect to a listed device
    S->>S: resolve_session_authz for the issuer, capped at VIEW
    S->>T: rc:request via field_grant
    T-->>B: the session, DTLS between B and T
    Note over S,T: the server carries no pixels
    R->>S: field-grant revoke
    S->>S: the row revoked, FR-163 re-check
    S->>T: the session ends within 60 s on every pod
```

**Two roads to mint one.**

| Road | Who | Gate |
|---|---|---|
| The web UI: `POST /api/tenant/{tid}/field-grant`, with list and `DELETE …/field-grant/{gid}` | a person holding `MANAGE_AGENTS` and `REMOTE_CONTROL` | the bits are decided first, then the body (`.claude/rules/security.md`, gate before body). Every listed device is resolved live in the org |
| The root CLI: `roomler field-grant mint\|revoke\|list`, over `rc:grant.request` on the origin's control socket | the origin device's owner, as in Part A, with `REMOTE_CONTROL` read at each use | the origin's `OriginPolicy.field_grant` names the devices this host may mint for. **An empty list, and a row from before the field, mint nothing. No value means every device.** Setting a device on that list needs `MANAGE_AGENTS` and `REMOTE_CONTROL`; clearing one needs `MANAGE_AGENTS` alone (the split FR-52 uses, `docs/external-access.md` §1) |

The CLI road is why no standing grant needs to exist: each release mints its own for two hours and revokes it at its
end (D6).

**How a grant ends.**

| Event | What happens | Where |
|---|---|---|
| A revoke, from the web, the CLI, or the release script's `finally` | the next request is refused. Live sessions end at once on the pod that took the revoke, and within one FR-163 pass on every other pod | the row's `revoked_at`. FR-163's `recheck_here` (`access.rs:149`) reads the grant for a session admitted through one |
| Expiry (at most 24 h, 2 h by default, D4) | the same | the row's `expires_at`, and the JWT's `exp` |
| The session budget is spent | no new session; the live ones run on | the row's `sessions_used` |
| The issuer leaves the org | the membership hook revokes their grants, as it does their enrollment keys | like `revoke_minted_by` |
| The issuer loses `REMOTE_CONTROL` (or `MANAGE_AGENTS`, for the logs) | refused at the next use. Live sessions end in FR-163's role-change pass | read at each use |
| The origin is removed or quarantined, or its `field_grant` list no longer names the device | a CLI-minted grant is refused for that device | read at each use |
| The switch, `ROOMLER__AUTH__FIELD_GRANTS`, goes off | every grant is refused, and the routes answer 404 | the kill |

**`field_grant_audit`.** A new collection with a 90-day TTL. It records each mint (who, which road, the origin, the
devices, the scopes, the expiry), each exchange (the client's address and browser family), each session (with its
`remote_audit` id), each refusal with its reason, and each revoke or expiry. `remote_audit` rows of a grant's session
carry `grant_id`. A failed write is logged and never blocks, as for the other audit collections.

### Part C: the release's field read, end to end

`scripts/release-field-read.cjs` runs on a fleet host whose daemon carries both origin flags. It needs no password in
its environment, and no person's browser:

1. `roomler update push` for the release's rows. It prints each result and keeps the refusals.
2. It waits on `roomler devices --json` until each pushed row reports the version, or until its deadline.
3. `roomler field-grant mint` for the devices of the RC read, with a two-hour lifetime and the release as its label,
   written to a 0600 file.
4. One session per class with `ui/e2e/rc-browser-class.spec.ts`, which reads the grant file (`RC_CLASS_GRANT_FILE`)
   instead of signing in.
5. `scripts/rc-pair.cjs --api env` with the field session as its bearer, for the lines a release names (#5064's packet
   size on a relayed session, #5039's heartbeat fields).
6. `roomler field-grant revoke`, always, in a `finally`. It ends by printing one evidence block: versions, results,
   the session line, the pair's read, and the grant's id.

The `ship-it` skill's after-publication step points at it.

### The invariants this design keeps

| Invariant | How |
|---|---|
| The server coordinates and never carries plaintext | a grant changes who is admitted, not the path. The session is P2P or relayed ciphertext like every other. A push is a control frame, and the bytes come from the release feed, verified on the device |
| `is_member(tid)` is not authorization | every target, listed device and origin is resolved **live** within the org. A foreign id 404s. The principal's bits are read at each use, never cached in a token |
| One daemon per enrolled machine | both legs ride the origin's one `roomlerd` and its control socket. The rig is a browser process, not a node. There is no release agent and no second install |
| `EXEC_DEVICE`, `SSH_DEVICE`, `RECORD_REMOTE_SCREEN` stay out of managed roles below `ADMINISTRATOR` | untouched. A grant's ceiling has no recording, no files, no exec and no SSH, whatever the issuer holds |
| The additive reconcile (`docs/permissions.md` §3) | **no permission bit is added.** A new bit would ride `stored \| definition` into every org's managed roles at the next boot, and removing it again would revoke nothing. The new rights are a device flag, set per device, and a credential row, minted per grant |
| `Some([])` means deny, `None` means no policy | there is no "every device" value. An origin's empty `field_grant` list mints nothing, and so does an absent one |
| A removed thing answers nothing | the live readers everywhere: a removed origin, target or listed device acts and answers as absent |
| A gated write decides its gate before its body | every new write takes `Result<Json<T>, JsonRejection>` after its gate, under `gate_before_body` |

### Alternatives weighed

| For | Alternative | Why not |
|---|---|---|
| The push | **a scoped service key**: a bearer that calls the HTTP route from a script or CI | a standing secret off any device. Whoever holds the file pushes the fleet from anywhere until someone remembers to revoke it. The CLI leg's credential is the origin's own agent token, status-checked on every use (`AuthAgent`, `.claude/rules/security.md`), and the act needs root on a flagged host |
| The push | **an admin's sign-in in a script**, which is what the deleted script did | an irrevocable session with every right that admin holds, and nothing in the repository |
| The push | **`roomler exec` running the target's own updater** | needs `EXEC_DEVICE` and exec on every target, a root shell for a narrower act. It reaches no device with exec off, and on a Mac the ask forces over both halves |
| The viewer | **a test account's password** in the rig's key file | the problem itself: a password against production, and an irrevocable session with every right of the account |
| The viewer | **a viewer inside the daemon**, device to device over the overlay | it reads the wrong thing. A release's RC reads are the browser's: its SCTP packet size and the web app's paint path. It would also put a controller into a SYSTEM/root process on every host, a host-to-host road for any compromise |
| The viewer | **FR-52's external access** | a password again (the device's), a signed-in account, and a consent prompt meant for outsiders |
| Both | **general personal access tokens** for the whole API | the long-term shape may be scoped tokens for every route, but the first one should be the narrowest. A grant is type-distinct, decided by its row, audited and bounded, so a later general kind can take the same shape (out of scope) |

## Phases

The server phases ship before the agent phases that use them. Each phase's PR adds a `## Step log` row to #5082.

| Phase | What | Kill switch | Status |
|---|---|---|---|
| P0 | This spec, the registry row and #5082. Then the FAILING read (AC1), an inventory of every call the RC page makes, to size the allowlist, and a check that an agent's decoder ignores an unknown field on `rc:request` | — | claimed |
| P1 | `update_audit`, written by both web routes, and its read route | `ROOMLER__RC__UPDATE_AUDIT` (on; off writes no row) | not started |
| P2 | Part A: `OriginPolicy.update` with its route and the device page's switch, `UpdatePushPolicy.may_cut` (D3), `rc:update.request` / `rc:update.response`, the server leg, the LocalAPI verb, `roomler update push` | `ROOMLER__RC__UPDATE_REQUEST` (off by default); the device flag (off by default) | not started |
| P3 | Part B on the server: the two token types, `field_grants`, the web mint, list and revoke, the exchange, `FieldViewer` and its allowlist, the WS filter, the ceiling, FR-163's pass reading the grant, `field_grant_audit`, the membership hook | `ROOMLER__AUTH__FIELD_GRANTS` (off by default) | not started |
| P4 | The CLI road: `rc:grant.request`, `OriginPolicy.field_grant` and its route, `roomler field-grant mint\|revoke\|list` | P3's switch; the device list (empty by default) | not started |
| P5 | The web app's field-read page, which calls only the allowlisted routes. The rig: `RC_CLASS_GRANT_FILE` in the spec, the field session as `rc-pair.cjs`'s bearer, and D7's refusal | the environment: unset keeps today's sign-in | not started |
| P6 | `scripts/release-field-read.cjs` and the `ship-it` skill's step | — | not started |
| P7 | Docs: a new `docs/release-field-verification.md`; `docs/fleet-rpc.md` (the update leg beside exec's), `docs/rc-field-rig.md` (the grant), `docs/security-baseline.md` and `.claude/rules/security.md` (the new credential kind and its rules), `docs/permissions.md` §6 (why there is no bit); a `docs/README.md` row | — | not started |
| P8 | The field verification on a release (AC2 to AC6) | — | not started |

## Acceptance criteria

- [ ] AC1: FAILING first. On the deploy that is current when P2 merges, the release-field-read steps, run with the
      tools as they stand, fail: no repository tool pushes an update (the root CLI has no verb), and the rig opens no
      session without a password in its environment. Recorded in the field log with the version.
- [ ] AC2: `roomler update push`, from a fleet host whose origin is flagged, reaches a Windows and a Linux device
      (`delivered: true`, `waits: true`), and each runs the pushed version within its deadline; an idle one installs at
      once. An origin without the flag is refused `origin_not_allowed`, and a target in another org `not_found`. Each
      attempt is one `update_audit` row, refusals included, and the web route's pushes write rows too.
- [ ] AC3: no CLI push cuts live work by surprise. A Windows device with a live RC session waits (FR-156's look), and
      installs only when the session ends or its deadline passes with FR-156's notice. A Mac that does not advertise
      `update-wait` is refused `would_cut` with nothing sent, and is pushed only once its `may_cut` is set (D3) or
      FR-156 P2c ships. A downgrade pin is refused, with no way to force it.
- [ ] AC4: a grant minted from the root CLI opens one RC session from a headless browser on a fleet host to a listed
      device. The rig's session line reads rank one with its `painted_by`, `rc-pair.cjs` reads the device's lines with
      the field session, and the device's `remote_audit` row names the grant.
- [ ] AC5: the grant refuses everything outside it, each read on production with its refusal: an unlisted device and a
      foreign one (404); a route off the allowlist (401); input without `rc.input`; clipboard, files and recording; a WS
      frame whose tag is off the allowlist; the exchange after a revoke, after expiry and after the session budget; a
      session after the issuer loses `REMOTE_CONTROL`. After a revoke, a live session ends within 60 s on every pod.
- [ ] AC6: a release's field verification runs end to end with `scripts/release-field-read.cjs` on a release version,
      with no password in its environment and no person's browser connected: the push, the versions, one RC read, the
      lines the release names, the revoke. Recorded as `## Result — field-verified on <version>` on #5082.
- [ ] AC7: no permission bit is added, `no_managed_role_below_administrator_seeds_a_root_shell`
      (`crates/db/src/models/role.rs:422`) is unchanged and green, and unit tests show that `verify_access_token`
      refuses both new token types and that neither new type passes another's gate.
- [ ] AC8: Docs updated/created with diagrams: `docs/release-field-verification.md` and the docs P7 names, linked from
      `docs/README.md`.

## Open decisions

- **D1: the grant's principal.** Proposed: **its issuer**. Every existing gate is then evaluated against a real
  person, FR-163 ends the grant with that person's access, and the audit names someone. The other choice is a
  non-person service principal with a role of its own. That is a new kind of member, its bits would be a role's, and a
  managed one would ride the additive reconcile.
- **D2: the CLI push's deadline.** Proposed: **always the periodic budget, 7 × 3600 s**, so a CLI push is never harsher
  than the device's own updater. The other choice is a shorter `--deadline` where a device's policy allows it.
- **D3: `UpdatePushPolicy.may_cut`.** Proposed: **a device flag, off by default**, set by `MANAGE_AGENTS` and shown on
  the device page. It lets the CLI push a device that cannot wait (a Mac before FR-156 P2c, an older agent), for a lab
  device nobody uses. The other choice is none: such devices wait for their own updater.
- **D4: the grant's bounds.** Proposed: 1 to 8 devices, a lifetime of at most 24 h (2 h by default), 10 sessions by
  default, a field session of 15 min.
- **D5: who may revoke and list.** Proposed: the issuer, and any `MANAGE_AGENTS` holder of the org.
- **D6: the CLI road to mint (P4).** Proposed: **build it**, so that no standing grant lives in a key file. Without it,
  a web-minted grant of up to 24 h sits in the release host's key file between releases.
- **D7: the rig's password sign-in.** Proposed: once AC6 holds, the spec refuses a password sign-in when its base URL is
  the production origin, and keeps it for a lab server.
- **D8: the web route's push.** Proposed: **not changed here.** Whether the device page's button also follows Part A's
  live-work rule is FR-156's question, since it owns the web push's arm.

## Out of scope

- A general personal-access-token or API-key system for the whole API.
- Making user sessions revocable (`docs/known-issues.md`).
- Signing the updater's manifest (`docs/known-issues.md`).
- A viewer inside the daemon, and any device-to-device control.
- The web route's push, its `force`, and FR-156's own arms, including the Mac's (P2c).
- GitHub Actions holding any fleet credential. The read runs on a fleet host.
- FR-100's pinned devices: a grant session to a pinned device follows FR-100's rules when they land. No device of a
  release's read is pinned today.

## Related

[FR-2](FR-2-pin-update-downgrade-guard.md) (#770), [FR-51](FR-51-ephemeral-nodes.md) (#1095),
[FR-52](FR-52-cross-org-remote-access.md) (#1100), [FR-67](FR-67-update-outcome-observability.md) (#1267),
[FR-100](FR-100-controller-identity.md) (#2092), [FR-151](FR-151-mac-update-waits-for-live-work.md) (#4288),
[FR-156](FR-156-update-never-cuts-live-work-by-surprise.md) (#4491),
[FR-163](FR-163-access-ends-with-membership.md) (#4835), [FR-167](FR-167-rc-media-pipeline-finished.md) (#4958) and its
L6 rig (#4989), #5039, #5064.

## Field log

- 2026-12-19, the 0.4.250 release, from the cutter's record. No update could be pushed by hand. The private script that
  called the push route had been deleted with an unrelated cleanup on 2026-12-14, and the root CLI has no verb. Every
  row of the release waited for its own updater. A Mac laptop with remote execution off could be pushed only from the
  web UI.
- 2026-12-19, the same release. Its only after-publication RC reads, #5064's `sctp_packet=1188` on a relayed session
  and #5039's heartbeat fields, were **not run**, twice. The one signed-in browser they need was not connected. The L6
  rig could not stand in without a password in its environment.
