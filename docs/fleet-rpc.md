# Fleet RPC — remote command execution

Run a command on a trusted device from the CLI or the web UI, get its output
back, and leave an audit trail. Built for the case where a device is
misbehaving and the person who can diagnose it is somewhere else.

## Why it exists

The daemon already answers a rich diagnostic protocol — `status`, `peers` with
per-carrier debug, netstack `ping`, `config`, `tail-log` — but only to a caller
on the same host (`tunnel_core::localapi`, an ACL-gated named pipe / unix
socket). Everything needed to explain a bad overlay carrier is one pipe away
from someone standing at the machine and unreachable from anywhere else.

That made every hypothesis in a remote investigation cost a human round trip:
"please run this in an elevated pwsh and paste the output." Fleet RPC removes
that loop.

**Reading a remote log: always `roomler exec <host> -- roomler logs`** (with
`--grep <pat>` / `-n <lines>` / `--source daemon|service|installer|panic`;
`installer` is the per-Machine MSI's own steps on Windows, #3230), never a path
guess. The daemon resolves its OWN log file — the path depends on the service
role, the running user, and a UTC-dated suffix, and a Windows host carries
two decoy `roomlerd.log*` files (the SCM supervisor's and the updater's).
Path archaeology has produced a false "the agent's logging is dead" verdict
twice (2026-08-07 and 2026-08-09); the verb existed both times.

**What reaches that log.** The daemon keeps lines by `RUST_LOG` when its environment
sets one, and otherwise by its default: `roomlerd` and `tunnel_core` at INFO,
everything else at WARN (`crates/agent-core/src/logging.rs:503`). Either way it then
keeps INFO from two targets that no shipped unit names
(`crates/agent-core/src/logging.rs:598`, #1928):

| Target | Its INFO lines |
|---|---|
| `roomler_localapi` | The LocalAPI listeners coming up and going down, and the person socket's up and down (FR-27 P11). Its per-connection lines are DEBUG and stay off. |
| `roomler_node_core::logging` | One: #3438's "this console has no window", at a worker's start. |

A `RUST_LOG` that already decides about a target is used as written: it has a
directive for the target, for a module under it or for any prefix of its name
(`EnvFilter` matches targets by prefix), or a bare level of `info` or finer. So
`RUST_LOG=debug` still logs both at DEBUG, and `roomler_localapi=off` keeps the crate
silent. An empty or wholly invalid `RUST_LOG` is left alone too: `EnvFilter` then
logs ERROR from every target. Three directives are added whatever the spec says:
`turn::client::relay_conn=error` (`crates/agent-core/src/logging.rs:541`),
`tunnel_core::overlay::sockbuf=info` (`crates/agent-core/src/logging.rs:552`) and
`tunnel_core::overlay::route_guard=info` (`crates/agent-core/src/logging.rs:564`), the
target of the overlay route guard's INFO lines (#4380, #5318, #5371,
[overlay-communication.md §8](overlay-communication.md#8-failure-handling)).

## Transport

Commands ride the agent's **existing control WebSocket**, not the overlay.

That is deliberate: the diagnostics this exists for are most needed exactly
when the mesh is broken, so a transport that depends on the mesh would be
unavailable in the case that motivated the feature. An overlay-direct path
(lower latency, works when the *server* is unreachable) is a later phase, and
selection will prefer it only when a carrier is actually up.

```
CLI:  roomler → local daemon (LocalAPI) → rc:rpc.request → API pod
                                                             │
UI:   browser → POST …/agent/{id}/exec ──────────────────────┤
                                                             ▼
                                   [gates 1–3 + audit + mint request_id]
                                                             │
                                            PodBus (if the agent is elsewhere)
                                                             ▼
                                   hub.send_to_agent(rc:rpc.exec) → device
                                                             │
                                   rc:rpc.result ────────────┘
```

Wire variants live in `crates/remote_control/src/signaling.rs`:

| Tag | Direction | Purpose |
|-----|-----------|---------|
| `rc:rpc.exec` | server → agent | run one bounded command |
| `rc:rpc.cancel` | server → agent | kill it and its process tree |
| `rc:rpc.result` | agent → server | the answer (always sent) |
| `rc:rpc.request` | agent → server | the `roomler exec` leg |
| `rc:rpc.response` | server → agent | its answer |

**Capability gate.** An agent that predates the feature drops an unknown
`ServerMsg` tag in its `Err(e) => debug!` branch. For `Goodbye`/`UpdateNow`
that is harmless; here a caller is *blocked on the answer*, so silence reads as
a hung device. `AgentCaps.rpc` must contain `exec`, and the server answers
`412` when it doesn't. **This is the rule for any new `ServerMsg` a caller
awaits.**

**Only the target's answer resolves a command** (#4676). Each command's waiter
holds the agent id of the device the command went to (`ExecWaiters`,
[`hub.rs:4037`](../crates/modules/fleet/src/hub.rs#L4037)). Both places that
park a command fill it: `exec_on_agent`
([`hub.rs:3445`](../crates/modules/fleet/src/hub.rs#L3445)) and FR-94's
`start_exec` ([`hub.rs:3495`](../crates/modules/fleet/src/hub.rs#L3495)). An
answer reaches the hub from two places, and each passes the device that
answered:

| Where the answer comes from | The device it passes |
|---|---|
| The device's control connection: fleet's read loop, on `rc:rpc.result` ([`socket.rs:771-788`](../crates/modules/fleet/src/socket.rs#L771)) | the connection's own agent id, from its authenticated socket |
| The device's SYSTEM service: `POST /api/agent/service/rpc/{request_id}/result` ([`exec_service.rs:416-447`](../crates/modules/fleet/src/exec_service.rs#L416)) | the service credential's device, once `complete` matched the shared row to it |

`Hub::deliver_exec_result`
([`hub.rs:3507`](../crates/modules/fleet/src/hub.rs#L3507)) resolves a waiter
only for its target. The check and the removal are one step (`remove_if` in
`ExecWaiters::deliver`, [`hub.rs:4105`](../crates/modules/fleet/src/hub.rs#L4105)),
and every other answer leaves the waiter where it is: the target's own answer,
an end of the caller's access
([below](#a-call-in-flight-ends-with-its-callers-access-fr-163)), or the guard at
the caller's deadline
([`hub.rs:769`](../crates/modules/fleet/src/hub.rs#L769)), removes it, as for a
command nobody answers. A cancel resolves its caller the same way: the device
answers `rc:rpc.cancel` with an `rc:rpc.result` carrying `error`
([`hub.rs:3516`](../crates/modules/fleet/src/hub.rs#L3516)), at whatever point
the command has reached. On an agent from the release that carries this change
(FR-163 P2), a question still waiting on the device's person is withdrawn and
its panel taken down, and a command approved and not started does not start
(`withdraw_exec`, [`signaling.rs:10443`](../agents/roomlerd/src/signaling.rs#L10443)).
Its SYSTEM service keeps each cancel for as long as a request may run, the last
256 of them, so a command it claims after its cancel does not start either, and
its result says the caller cancelled it (`cancelled_first`,
[`exec_service.rs:2343`](../agents/roomlerd/src/exec_service.rs#L2343)). A
running command is killed with its process tree (`ExecEngine::cancel`,
[`exec.rs:2124`](../agents/roomlerd/src/exec.rs#L2124)).
What each caller does with the delivery:

| `ExecDelivery` | What it means | The read loop | The service route |
|---|---|---|---|
| `Resolved` | The answer came from the waiter's target, and its caller has the outcome. | nothing more | `delivered_here: true` |
| `Unknown` | No caller on this pod waits on the request: it gave up, or it waits on another pod. | a DEBUG line | `delivered_here: false`; the shared row holds the outcome |
| `NotTheTarget` | A caller waits on the request, and the answer did not come from its target. The waiter stays. | a WARN, once a second at most per connection, with the count since the last (`ResultLines`, [`socket.rs:2326`](../crates/modules/fleet/src/socket.rs#L2326)) | a WARN, and `delivered_here: false`; the shared row holds the outcome |

**The prompt names the asking org** (#2815). `rc:rpc.exec` carries the org's
display name, `tenant_name`, as `rc:request` does for a session. `authorize`
returns it from the tenant row that gate 1 already reads. On a multi-org
device the exec prompt then says "On behalf of «org»" by the same rule as a
screen-control prompt ([multi-org.md](multi-org.md) §8b). Before, it named the
enrollment's label, which on the primary enrollment is literally `primary`.

**An unanswered prompt says whether anyone could be asked** (#3982). The
question goes up as an SSH session's does: the native panel, else the desktop
companion, else a desktop notification, while the command waits on the consent
broker alone. A window that runs out with none of them showing the question
ends with SSH's sentence, naming the execution policy: "nobody could be asked
at this device — it has no prompt surface (…); answer with `roomlerd consent`
there, start the desktop app, or set this device's execution policy to auto".
Where the desktop app was up and a Mac's road from the question to it was
closed (#4140), the sentence names that cause instead: "nobody could be asked
at this device — the question could not reach the Roomler desktop app there
(…); answer with `roomlerd consent` there, or set this device's execution
policy to auto". Where the device's consent panel was showing another question
and nothing else showed this one (#4164), it says so, whatever the app's side
found: "nobody could be asked at this device — its consent panel was showing
another question, and nothing else there could show this one; answer with
`roomlerd consent` there, ask again once the panel is free, or set this
device's execution policy to auto". One a surface showed, which nobody answered, ends "the
operator at this device did not approve the command (Timeout)", as before. The
chain and its log line are in [remote-control.md §11.2](remote-control.md#112-consent),
its "Prompt surfaces" paragraph.

## The four gates

A command runs only if all four allow it. Each is owned by a different party,
so no single compromise is sufficient.

| # | Gate | Owner | Default |
|---|------|-------|---------|
| 1 | `TenantSettings.remote_exec_enabled` | org owner (`MANAGE_TENANT`) | **off** |
| 2 | `permissions::EXEC_DEVICE` (`1 << 27`) | role admin (`MANAGE_ROLES`) | not in `DEFAULT_ADMIN` |
| 3 | `Agent.exec_policy` (`ExecMode::Off`) | fleet admin (`MANAGE_AGENTS`) | **off** |
| 4 | agent-local `exec_enabled` config key | whoever holds the machine | **off** |

Gates 1–3 are evaluated by `routes::agent_exec::authorize`. Gate 4 is enforced
on the device and comes back as an `error` on the result, which is why a
refusal is a `200` with an error body rather than a transport failure.

Design notes worth keeping:

- **`ExecPolicy` is separate from `AccessPolicy`.** That one grants
  screen-view. "May watch your screen" must never be the same checkbox as
  "may run a root shell".
- **`EXEC_DEVICE` is not in `DEFAULT_ADMIN`**, though `VIEW_EXEC_AUDIT` is: an
  admin should see every command the fleet ran without silently gaining the
  power to run one. `REMOTE_CONTROL` is not equivalent — it is consent-gated,
  visible to whoever is at the machine, and runs as the interactive user.
- **Gate 4 is the one that survives a compromised server.** Everything else
  lives on the control plane. Clearing the key resets it to `false`, so
  `roomler config set exec_enabled` with no value can never turn it on.
- **`can_originate`** must be set on a device before its CLI may drive commands
  at *other* devices. Without it, compromising any enrolled laptop would
  inherit its owner's exec rights fleet-wide.

### A call in flight ends with its caller's access (FR-163)

A call is decided again while it waits on its device, for the person who asked,
by the rules a new call's gates 2 and 3 run: it ends when that person is not a
member of the device's org, does not hold `EXEC_DEVICE` there (`ADMINISTRATOR`
holds every bit), or is not on the device's exec allow-list, by its users or by
its roles. `authorize` and the decision share the two rules, `the_right`
([`access.rs:245`](../crates/modules/fleet/src/access.rs#L245)) and
`the_allow_list` ([`access.rs:275`](../crates/modules/fleet/src/access.rs#L275)).
Gate 1, the device's mode and shells, the device a command came from and
`exec_require_system` are not decided again. Each parked call holds the device's
org and the person who asked (`ExecCall`,
[`hub.rs:4157`](../crates/modules/fleet/src/hub.rs#L4157)), so the pod that
holds it lists its calls without a read (`exec_holders`,
[`hub/access.rs:111`](../crates/modules/fleet/src/hub/access.rs#L111)).

| What changes | Where and when the calls are decided | Which calls |
|---|---|---|
| a removal from the org | at once on the pod that took the removal (`member_removed`, [`access.rs:419`](../crates/modules/fleet/src/access.rs#L419)); every other pod that holds a socket of one of the org's devices is asked over `PodBus` (`rc.exec_access_recheck`), answers at once and runs its pass 750 ms later (`wire_exec_recheck`, [`access.rs:469`](../crates/modules/fleet/src/access.rs#L469)) | the person's, on the org's devices |
| a role given or taken, a role's permissions edited, a device's allow-list or owner edited, or a device's exec allow-list edited in its users or roles ([`agent_exec.rs:1149`](../crates/modules/fleet/src/agent_exec.rs#L1149), which queues this pass alone and fires no hook of another module) | one pass per org at a time on each pod, 750 ms after the change, through one queue for all of these changes (`roles_changed`, [`access.rs:442`](../crates/modules/fleet/src/access.rs#L442)) | every call on the org's devices |
| every `rc.access_recheck_secs` (60 s) | each pod's own pass, from the database (`spawn_exec_recheck`, [`access.rs:506`](../crates/modules/fleet/src/access.rs#L506)) | every call its hub holds |

A pass reads the person's membership and roles and the device's row from the
database (`decision_for`, [`access.rs:313`](../crates/modules/fleet/src/access.rs#L313)),
each on the primary, whatever the connection string prefers
(`get_member_permissions_on_the_primary`,
[`tenant.rs:931`](../crates/services/src/dao/tenant.rs#L931);
`member_live_role_ids_on_the_primary`,
[`:1002`](../crates/services/src/dao/tenant.rs#L1002);
`find_live_in_tenant_on_the_primary`,
[`agent.rs:565`](../crates/services/src/dao/agent.rs#L565)). A unit cell for
each read shows it does not go by a preference the connection string names
(`dao::tenant::tests::an_access_pass_reads_a_members_permissions_on_the_primary`,
`an_access_pass_reads_a_members_roles_on_the_primary`,
`an_access_pass_reads_the_orgs_role_rows_on_the_primary`,
`dao::agent::tests::an_access_pass_reads_the_devices_row_on_the_primary`).
A read that fails decides nothing: the call stands until the next pass, and a
WARN names it.

An end (`end_call`, [`access.rs:356`](../crates/modules/fleet/src/access.rs#L356)):

1. answers the caller at once with "access to this device ended", refused with
   the reason a new call would get: `no_permission` (not a member, or no
   `EXEC_DEVICE`) or `caller_not_allowed` (the allow-list). The call's audit row
   holds that reason in `denied`, with `ran_as`, the identity the command was
   sent to, and `duration_ms`, the time from the push to the end
   ([`agent_exec.rs:626`](../crates/modules/fleet/src/agent_exec.rs#L626)). A row
   with both `denied` and `ran_as` set is a call that was sent to the device and
   ended before its result: the command may have run until the device stopped
   it. The admin list reads it as "access ended", the gate's label after it. The
   end and the device's answer each take the call's waiter in one step
   (`end_exec_for_access`,
   [`hub/access.rs:137`](../crates/modules/fleet/src/hub/access.rs#L137)):
   whichever takes it answers the caller, and only it. The caller of a command
   for the device's SYSTEM service is answered the same way, through its wait
   (`await_service_result`,
   [`exec_service.rs:519`](../crates/modules/fleet/src/exec_service.rs#L519)).
   When the service claimed the command and the worker answered first, the
   caller waits for the row's result, parked again for its person on that device
   (`park_service_exec_again`,
   [`hub/access.rs:162`](../crates/modules/fleet/src/hub/access.rs#L162)), so a
   pass still ends the call. It is parked again once
   ([`exec_service.rs:501`](../crates/modules/fleet/src/exec_service.rs#L501)).
   A pass that runs between the worker's answer and that re-park finds no call
   to end, and the next pass or the periodic re-check (`rc.access_recheck_secs`)
   ends it. After a second worker answer the call is not parked again
   ([`exec_service.rs:516`](../crates/modules/fleet/src/exec_service.rs#L516)),
   and it then ends at the row's result or its deadline;
2. withdraws a command for the device's SYSTEM service from its queue
   (`exec_pending.cancel`), so a claim after the withdrawal does not start it;
3. tells the device `rc:rpc.cancel`, which ends the command at whatever point it
   has reached ([above](#transport)). The cancel is sent once, to the device's
   connection on the pod that holds the call, as the caller's own cancel route
   sends it. A device that is away at that moment, or connected to another pod,
   runs the command to its own limit (at most 5 min, `exec_limits::MAX_TIMEOUT_MS`,
   [`models.rs:2009`](../crates/remote_control/src/models.rs#L2009)), and its
   late result is dropped. The waiter is parked just before the call is sent
   (`exec_on_agent`, [`hub.rs:3510-3519`](../crates/modules/fleet/src/hub.rs#L3510);
   `start_exec`, [`hub.rs:3560-3567`](../crates/modules/fleet/src/hub.rs#L3560)),
   so an end that lands in that instant can send its cancel first. A worker that
   does not hold the request then runs the command to its own limit. On the
   SYSTEM service path the row's withdrawal comes first (item 2), so the claim
   fails.

```mermaid
sequenceDiagram
    participant C as Caller
    participant P as Pod that holds the call
    participant D as Device
    Note over P: a change of membership or rights, or the re-check
    P->>P: decide the person: member, EXEC_DEVICE, the exec allow-list
    P-->>C: refused: no_permission or caller_not_allowed
    P->>D: rc:rpc.cancel
    Note over D: an agent from the release that carries this change
    D->>D: withdraw the question, or do not start, or kill the run
```

Each end writes one INFO line, `rc access ended`, with `user`, `agent`,
`exec_request`, `cause` and `why` (`ended`,
[`access.rs:116`](../crates/modules/fleet/src/access.rs#L116)). A command sent
to several devices at once parks one call per device, and each is decided on its
own. `rc.device_access_ends` (default `true`) is the kill switch: off, nothing in
this section ends a call. Who a new call admits does not depend on it.

## Privilege

Commands run privileged on purpose: the diagnostics that matter
(`Get-NetFirewallRule`, `netsh`, route tables, service state) need it, and the
admin UI says so in those words on both the console and the policy dialog.
**Root** under systemd, and on Windows **SYSTEM through the device's
service** once an administrator has anchored the device (FR-94,
`docs/fr/FR-94-fleet-rpc-system-on-windows.md`).

### Who runs the command

| Device | Without an anchor | Anchored (FR-94) |
|---|---|---|
| Linux (systemd), supervised Mac | root | n/a: already root |
| Windows, SystemContext mode | SYSTEM, in the console session (the worker is SYSTEM) | SYSTEM in session 0, through the service |
| Windows, attended install, an admin signed in | **that user**, elevated, session 1 (#2021) | SYSTEM in session 0, through the service |
| Windows, attended install, a standard user signed in | **that user**, Medium integrity: no admin rights | SYSTEM in session 0, through the service |
| Windows, nobody signed in | offline: no worker holds the socket | offline, the same (D3, the service owning the socket, is out of scope) |

Before FR-94, Fleet RPC ran in whatever process held the agent socket, and on
an attended Windows install that is the **worker in the console session**,
running as the signed-in user. A corporate laptop's commands then acted as the
employee (their Kerberos/NTLM identity on every share), and a standard user's
had no admin rights at all.

### The SYSTEM path

```mermaid
sequenceDiagram
  participant A as admin (roomler exec / UI)
  participant S as server (any pod)
  participant W as worker (session 1, the user)
  participant V as service (session 0, SYSTEM)
  A->>S: POST /api/tenant/{tid}/agent/{id}/exec
  S->>S: gates 1–3, exec_pending {request_id, command, run_as, claim_by}
  S->>W: rc:rpc.exec {request_id, …, via_service: true}
  W->>W: the person's exec_enabled, then consent
  W->>V: doorbell {request_id} (a pipe, no authority at all)
  V->>V: the anchor's exec_enabled
  V->>S: POST /api/agent/service/rpc/{request_id}/claim (the anchor's credential)
  S-->>V: the command (single use, this device only, inside the claim window)
  V->>V: run as SYSTEM: same timeout, output cap, redaction, tree kill
  V->>S: POST …/rpc/{request_id}/result
  S->>A: 200 {outcome, ran_as: "system"}
```

⚠️ **The invariant: nothing the signed-in user can write may decide what
SYSTEM runs.** The worker is the user's process and its config is the user's
file, so the service takes nothing from it but a request id. The command comes
from the server, fetched with a credential the user cannot read, from an
origin the user cannot change, and the output goes back to the server, never
to a local pipe. What each attempt to get around that meets:

| Attempt | What stops it |
|---|---|
| Ring the doorbell with a made-up or stale request id | the claim: the server has nothing pending under it for this device (404, audited `claim_refused`) |
| Point the user's config at another server | the service never reads it: its origin is in the anchor |
| An anchor that no administrator wrote through `roomlerd anchor` | the service reads the anchor only from `HKLM\SOFTWARE\Roomler\ExecService`, a key that SYSTEM or Administrators own and no other account may change, read or create (`machine_key.rs`, #3737); no file is read as one ([Where the anchor lives](#where-the-anchor-lives-3737)) |
| Squat the doorbell's pipe name | the worker refuses a pipe SYSTEM does not own; the service's `first_pipe_instance` refuses to share the name |
| Read SYSTEM's output | it is posted from the service to the server over HTTPS |
| An http origin, to rewrite the claim on the path | the anchor accepts https only (loopback excepted, for tests) |

**An update waits for the command (#4244).** The worker's periodic update
cannot see a command the service runs, so the service counts each one it
holds, from its claim until its result is posted, and never past 8 min
(`HeldRuns`, `agents/roomlerd/src/exec_service.rs:730`). Its health answer
carries that count (`exec_runs`): a number, never which command or whose, to
the callers the pipe already admits. The worker asks for it at each decision,
and defers on it as on a command of its own
([installation.md](installation.md#a-command-the-system-service-runs-4244)).

### Anchoring a device

From an **elevated** prompt on the device:

```
roomlerd anchor create --server https://roomler.ai --token <enrollment-token> --device <device id> [--ssh system]
roomlerd anchor status            # what is anchored (never the credential)
roomlerd anchor exec on|off       # the anchor's half of gate 4
roomlerd anchor ssh off|console_user|system   # FR-105: roomler SSH through this service too
roomlerd anchor remove            # this machine stops offering SYSTEM exec
```

- **The anchor's SSH ceiling** (FR-105, from 0.4.136) is **off** by default, so
  no anchor gains SYSTEM SSH by updating. `system` lets roomler SSH sessions run
  through the same service as SYSTEM (session 0) or as the signed-in user;
  `console_user` allows only the latter. `anchor status` then prints the
  service's own SSH host key fingerprint. How the session gets there, and why
  nothing the signed-in user writes can widen it:
  [`roomler-ssh.md`](roomler-ssh.md) § Through the device's SYSTEM service.

- The device is **named**, not derived: on an attended install the enrollment
  belongs to the user who made it, and `machine_id` hashes that user's config
  path, so "re-enroll this machine" from another account mints another device.
- The enrollment token is single use and burned only once every check passes
  (the org is not archived, the admin who minted the token may still enroll
  devices there, live device, same org, Windows, host name matches the device
  unless `--force`).
- The anchor lives in the registry key `HKLM\SOFTWARE\Roomler\ExecService`
  (SYSTEM and Administrators only, #3737; [below](#where-the-anchor-lives-3737)).
  The worker learns from the service, every 30 s, which device it is anchored
  for, and offers the `exec-system` capability on that connection only. No
  restart is needed either way.

#### Where the anchor lives (#3737)

The anchor is a registry key, `HKLM\SOFTWARE\Roomler\ExecService` (the 64-bit
view), and nothing else. The service reads it through `exec_service::store`
(`agents/roomlerd/src/exec_service.rs`) and judges it with
`crates/agent-core/src/machine_key.rs`.

| Value | Holds | Written by |
|---|---|---|
| `Anchor` | the anchor: server origin, org, device, the service's credential, `exec_enabled`, the SSH ceiling (JSON, as `anchor.json` held it) | `roomlerd anchor create`, `exec` and `ssh`, elevated, and Setup's elevated anchor step (FR-104); the SYSTEM service when it renews its credential, and once at an upgrade (the copy below) |
| `SshHostKey` | the service's SSH host key (FR-105, OpenSSH PEM) | `anchor create` and `anchor ssh` when the ceiling is above off; the SYSTEM service whenever the device is anchored and the key holds none, whatever the ceiling (its endpoint publisher makes one) |
| `LegacyCopy` | what the one-time copy did: `at`, `outcome` (`pending`, `copied`, `none` or `refused`; `removed` after `anchor remove`), `why`, `agent_id`, `anchored_at`, and `earlier`, the outcomes it had before. No secret | the SYSTEM service at its first start on a build with #3737; `anchor create` when it is not there; `anchor remove` updates it |

- **What the service takes.** It reads the key only when SYSTEM or
  Administrators own it (TrustedInstaller counts), no rule in its DACL lets
  another account change it or read its values, and its parent,
  `HKLM\SOFTWARE\Roomler`, lets no other account change it, counting what the
  parent hands down to a key made below it later. Only SYSTEM and
  Administrators may create a key below `HKLM\SOFTWARE`, and a key never moves
  from one parent to another. Both keys are opened themselves
  (`REG_OPTION_OPEN_LINK`): a registry link at `Roomler` or `ExecService` is
  refused, never followed, by the reader and by every writer.
- **What the writer makes.** The key is created with exactly
  `O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)`, below a parent the writer creates
  owned by Administrators (`O:BA`, the DACL what `HKLM\SOFTWARE` hands down),
  whoever creates it: a policy that gives what an administrator makes to the
  administrator's own account would otherwise leave a parent the check
  refuses. `anchor create` gives an existing parent that its caller's own
  account owns to Administrators, by handle, when that alone stands in the
  way; a parent that fails for any other reason is left as it is.
- **A key that fails the check** is made again by a writer: deleted, through
  the handle it was judged on, and created again with that exact owner and
  DACL, never sealed where it stands. Deleting it makes every handle opened
  while it was loose fail, so nothing written through one later, or put in
  the key before, is read as the key's. Its `LegacyCopy` is read first and
  written back first, so the copy stays shut. The steps run in that order, so
  a stop at any of them leaves no key, or a sealed key that holds nothing of
  the loose one but its `LegacyCopy`. A key with a key below it, which
  roomlerd never makes, is not made again: delete it from an elevated prompt.
  The SYSTEM service's copy never makes a key again. Every write is read back
  through the service's own check, so an anchor the service would not use is
  an error at `anchor create`, not a device that quietly stays unanchored.
- **No file is read as an anchor**, and no switch makes one be. Builds before
  #3737 kept the anchor in `%ProgramData%\roomler\roomler\exec-service\anchor.json`
  and the host key beside it. Only the one-time copy reads them, once.

**The one-time copy.** The SYSTEM service's first start on a build with #3737
runs it before the doorbell opens (`store::copy_legacy_once`). The command line
and the worker never do.

```mermaid
flowchart TD
  S[service start] --> M{LegacyCopy value?}
  M -- yes --> D[doorbell up; the anchor comes from the key only]
  M -- no --> W[write LegacyCopy = pending]
  W -- fails --> F[logged; nothing copied; the next start tries again] --> D
  W --> K{"ROOMLERD_EXEC_ANCHOR_COPY=0?"}
  K -- yes --> R
  K -- no --> A{Anchor value there already?}
  A -- yes --> N[LegacyCopy = none] --> D
  A -- no --> L{anchor.json in exec-service?}
  L -- no --> N
  L -- yes --> V{"the FR-94 reader, no link on the way, the exact owner and DACL anchor create wrote, https, valid"}
  V -- pass --> C[SshHostKey, then Anchor; LegacyCopy = copied] --> D
  V -- fail --> R[LegacyCopy = refused, and why] --> D
```

- The marker is written before anything is read, so nothing is ever copied
  without it, and a start that finds it copies nothing: nothing that appears
  in the machine folder after it is copied. A start that cannot write it, or
  cannot make the key (its parent fails the check, say), copies nothing, and
  the copy runs again at the next start, until it has recorded an outcome.
- It takes the folder and the file only with the owner and DACL every build
  gave them (`O:BA`, a protected DACL of SYSTEM and Administrators alone), the
  host key under the same rule, and an anchor at an https origin that is not
  on this machine: `localhost`, a name below `.localhost`, a loopback or an
  unspecified address is a lab's origin. The files are read below the handle
  the folder was judged on, so the folder judged is the folder read.
- It writes the anchor as this build's writer would, the keys a newer build
  added kept, and leaves the files where they are.
- The service log says what it did, once: `exec-service: one-time anchor copy`,
  with `outcome=`.

**What a refused anchor shows.** An anchor the copy refused, or a key that fails
the check, leaves the device unanchored as far as the service is concerned:

- the service's health answers `anchored: false` with a `problem` that says why
  (for a refused copy, the reason and the command to anchor again; for a copy
  that started and did not finish, `pending`, the same command), and the
  worker logs `exec-service: the SYSTEM service's anchor is not used` with it;
- the worker stops offering `exec-system` at its next heartbeat, so commands
  take the worker path (`ran_as=worker`), or are refused with `SystemRequired`
  where the org requires SYSTEM;
- `roomlerd anchor status` (elevated) prints the reason;
- the device page still reads *Anchored*: that is the server's record.

The way back is `roomlerd anchor create … --force` from an elevated prompt, or
Setup with an anchor-capable token. `anchor remove` retires the report: the
marker then reads `removed`, with when, and keeps what it said before in
`earlier`.

**Rollback.** A build before #3737 reads only the file, which the copy left in
place, and its credential is still live: a renewal never revokes the earlier
credential of the same anchor. `anchor create` and `anchor remove` on a build
with #3737 delete the file and the host key beside it, so a rollback after
either finds no anchor and takes the worker path, rather than offering an
anchor the server no longer accepts. They delete by handle, and only where an
earlier build left the files: `exec-service` is opened itself (a junction or a
symbolic link there, or on the way to it, is refused) and must have exactly
the owner and DACL `anchor create` gave it, which no account but SYSTEM or an
administrator can give a folder; each file is opened below that folder's
handle, never through a link, and deleted through its own handle only when it
is a plain file with exactly the owner and DACL `anchor create` gave it.
Anything else is left as it is, and logged. The `exec-service` folder itself
stays. After a downgrade, remove an anchor with the newer build, or run
`anchor remove` again after the upgrade: an older build's `anchor remove`
changes only the file, so the upgrade finds the key's anchor again.

**Kill switch.** `ROOMLERD_EXEC_ANCHOR_COPY=0` in the service's own
`Environment`: the first start copies nothing and records `refused`, "switched
off". Anchor the device again to recover. `ROOMLERD_EXEC_VIA_SERVICE=0` and
`rc.exec_via_service = false` stop the service path as before.

An uninstall leaves the key, as it leaves `%ProgramData%\roomler`
([`installation.md`](installation.md#uninstall-every-platform)).

#### The wizard anchors, with the token it installs with (FR-104)

Roomler Setup anchors a machine-wide install (**Daemon — system** or **Daemon —
machine**) itself, so nobody needs to open an elevated prompt afterwards:

- **The token says so.** In the enrollment dialog, on the Windows tab for a
  machine-wide scope, an administrator ticks *Also let administrators run
  commands as SYSTEM on this device*. The server mints the token with an
  `anchor` claim (`POST …/agent/enroll-token {"anchor": true}`,
  `MANAGE_AGENTS`) and logs that choice with the token's `jti`.
- **One token, two uses, one device.** Enrolling records the token's `jti` on the
  device row (`enrolled_with_jti`). `POST /api/agent/anchor` then accepts an
  `anchor` token a second time, for exactly that device, once: it claims
  `"{jti}:anchor"` in `used_tokens` (`exec_service.rs` anchor route). Any other
  device, and a second anchor, is refused. A token without the claim is single
  use across both purposes, as before.
- **The wizard never holds the service's credential.** After the enrollment it
  runs `roomlerd anchor create --server … --token <the same token> --device
  <the id it just enrolled> --force` in an **elevated child**
  (`updater::spawn_elevated`, a second administrator prompt). That child posts,
  receives and writes the credential, as an administrator running it by hand
  would. `--force` because the wizard enrolled this very host a moment before.
- **A declined prompt or a failure leaves the install complete** and unanchored.
  The Done page names why and carries the command to anchor later.
- **The script and manual paths** take the same token. The dialog then shows the
  anchor command to run from the same Administrator PowerShell.

```mermaid
sequenceDiagram
  participant A as admin (dashboard)
  participant W as wizard (Medium)
  participant E as roomlerd anchor (elevated child)
  participant S as server
  A->>S: enroll-token {anchor: true}
  S-->>A: token (claims anchor = true)
  A->>W: the token
  W->>S: POST /api/agent/enroll (claims jti)
  S-->>W: agent id, agent token (row.enrolled_with_jti = jti)
  W->>E: second administrator prompt, then anchor create --token --device
  E->>S: POST /api/agent/anchor (claims "jti:anchor", this device only)
  S-->>E: the service's credential
  E->>E: write the anchor key (SYSTEM + Administrators)
```

⚠️ **Whoever holds an anchor-capable token can anchor the device it enrolls,**
and so speak for that device's SYSTEM service (fake "ran as SYSTEM" results, on
that one device). That is FR-94's delegation for every enrollment token, made
narrower. The dialog says to give such a token only to the person installing as
an administrator; for a managed fleet, IT installs the Background service.

**One live anchor per device.** The service's credential carries the anchor's
id, and the server accepts it only while that is the device row's current
anchor. Anchoring again revokes the earlier one; so does
`DELETE /api/tenant/{tid}/agent/{id}/exec-anchor` (`MANAGE_AGENTS`), without
removing the device. The service renews its credential under the same anchor
well before its year runs out.

```mermaid
stateDiagram-v2
  [*] --> Unanchored
  Unanchored --> Anchored: roomlerd anchor create (elevated)
  Anchored --> Anchored: renew, same anchor_id
  Anchored --> Anchored: anchor create again, new anchor_id
  Anchored --> Unanchored: DELETE exec-anchor
  Anchored --> Removed: the device is removed (the anchor ends)
  Removed --> Unanchored: the same machine re-enrolls
```

| Event | The service's credential | Where a command goes |
|---|---|---|
| `roomlerd anchor create` | minted, carrying a new `anchor_id` | the service, once the device advertises `exec-system` (within about 75 s, no restart) |
| renewal | minted again under the same `anchor_id` | unchanged |
| `roomlerd anchor create` again | every earlier `anchor_id`'s credential refused (401) | the service holding the new anchor |
| `DELETE …/exec-anchor` | refused (401) | the worker, or refused where the org requires SYSTEM |
| `roomlerd anchor remove` on the device | gone from the key (and any file an earlier build kept); the server's record stays | the worker once the device stops advertising `exec-system`, or refused where the org requires SYSTEM |
| the device is removed | ended: the removal clears the anchor (401, "deleted", meanwhile) | nowhere: the device is gone |
| the same machine re-enrolls | **still refused** (401): the revived row has no anchor | the worker, until an administrator anchors it again |

⚠️ **Removing a device ends its anchor** (#2133). Re-enrolling the same machine
(the same `machine_id`) revives the removed row in place, as a new device
(`AgentDao::revive`, #3627): no anchor, and no exec policy either, since every
policy is back at its closed default
([`device-credentials.md`](device-credentials.md#a-revived-device-starts-from-a-new-devices-settings-3627)).
`AgentDao::soft_delete` also clears `exec_anchor` in the same update that
tombstones the row. The anchor file still on the machine is then
useless, since its credential names an anchor the server no longer records. The
device's commands go to the worker until an administrator runs
`roomlerd anchor create` again. Re-enrolling a device that was **never
removed** (a re-run wizard, `roomlerd re-enroll`) keeps its anchor. An
ephemeral enrollment's row is deleted outright (FR-51), so nothing of it can
come back either.

**Routing needs both halves:** the server's record of the anchor, and the
device's `exec-system` word. Either alone sends the command to the worker, as
before. `rc.exec_via_service = false` on the server turns the SYSTEM path off
everywhere; `ROOMLERD_EXEC_VIA_SERVICE=0` on a device withdraws its word.

The whole decision, in the order the code takes it (`agent_exec.rs`
`authorize`, then the dispatch; `exec_service.rs` `routes_via_service`). Every
refusal is audited:

```mermaid
flowchart TD
  R["a command: UI, CLI, bulk, or a device's rc:rpc.request"] --> G{"gates 1–3, and the originating device"}
  G -- no --> D1["refused"]
  G -- yes --> V{"via the service? Windows, anchored on the server,<br/>exec-system advertised on this pod, rc.exec_via_service on"}
  V -- no --> Q{"Windows, and the org requires SYSTEM?"}
  Q -- yes --> D2["refused: system_required"]
  Q -- no --> C{"run_as = console_user?"}
  C -- yes --> L{"Linux or macOS, and this connection<br/>advertises console-user? (FR-97 P5a)"}
  L -- no --> D3["refused: run_as_unavailable"]
  L -- yes --> PU["rc:rpc.exec run_as = console_user: the daemon drops<br/>to the person at its screen, ran_as = console_user"]
  PU --> T2{"someone at the screen?"}
  T2 -- no --> D6["refused on the device: nobody is signed in"]
  T2 -- "Linux: not known within 1.5 s (#3822);<br/>macOS: no owner of /dev/console within 1.5 s (#3853)" --> D7["refused on the device: could not tell, try again"]
  T2 -- "yes, but their account is not looked up<br/>within 1.5 s, or the lookup failed (#3853)" --> D8["refused on the device: could not look up the account, try again"]
  C -- no --> W["the process holding the agent socket runs it<br/>(Windows: the worker, ran_as = worker)"]
  V -- yes --> P["exec_pending row; rc:rpc.exec via_service to the worker"]
  P --> K{"the person's exec_enabled, consent,<br/>then the anchor's exec_enabled"}
  K -- no --> D4["refused on the device"]
  K -- yes --> A{"run_as"}
  A -- system --> S["SYSTEM in session 0, ran_as = system"]
  A -- console_user --> T{"someone signed in at the console?"}
  T -- yes --> U["that person's own token, ran_as = console_user"]
  T -- no --> D5["refused: nobody is signed in"]
```

**Gate 4 has two halves on this path**, and both must say yes: the person's
`exec_enabled` (the worker checks it before it rings, exactly as before) and the
anchor's (the service checks it before it claims).

**The account.** A Windows device's execution policy chooses who the service
runs a command as: **SYSTEM** (the default) or **the signed-in user**
(`run_as: console_user`), whom only SYSTEM can reach (`WTSQueryUserToken`), and
which is refused when nobody is signed in. Both need the service, so
`console_user` on a device that cannot take that path is refused
(`run_as_unavailable`) rather than run as the worker, which in SystemContext
mode is SYSTEM, the opposite of the policy. A policy `PUT` that does not name
`run_as` keeps the stored one: a stale client saving the policy must not turn
the signed-in user back into SYSTEM.

**Off Windows (FR-97 P5a)** the same policy means the person at the device's
screen: logind's seat0 on Linux, the owner of `/dev/console` on macOS. No
service is involved: the root daemon drops to them itself, by the drop a `named`
SSH account takes, and refuses when nobody is at the screen
([`roomler-ssh.md`](roomler-ssh.md) § `console_user` on Linux and macOS). On Linux
it asks who that is off its async worker, 1.5 s at most, through the seat0 lookup
a received file asks, and a lookup that gives no answer in that time, or fails,
refuses the command with "Could not tell who is signed in at this computer's
screen. Try again." in the result's `error`, never running it as anyone else
(#3822). A Mac asks who owns `/dev/console` the same way since #3853, and then on
both the person's account is looked up off the async worker too, through one lookup
in flight per account, 1.5 s at most. No answer in that time, or a lookup that
fails, refuses the command with `cannot run as "<name>": Could not look up the
account to run as in this computer's account database. Try again. (<why>)` in the
result's `error` (and `exec_audit`), again never running it as anyone else
([`roomler-ssh.md`](roomler-ssh.md) § The account is looked up off the async
worker). The
server says so in the frame (`rc:rpc.exec`'s `run_as`), and it is the one frame
field an older agent must never be sent, because it would ignore the field and
run the command as root:

| Where | What is checked | Source |
|---|---|---|
| The policy `PUT` | `console_user` off Windows needs the agent's stored `console-user` word | [`agent_exec.rs:1108`](../crates/modules/fleet/src/agent_exec.rs#L1108) |
| Every command (`authorize`) | the connection on this pod advertises `console-user`, else `run_as_unavailable` | [`agent_exec.rs:407`](../crates/modules/fleet/src/agent_exec.rs#L407) |
| The push itself | the hub refuses a frame carrying `run_as` to a connection without the word, whoever the caller | [`hub.rs:3439`](../crates/modules/fleet/src/hub.rs#L3439) |
| The device | `run_as` is honoured through `exec_service::run_as_of`; an unknown word is refused before the consent prompt | [`signaling.rs:7335`](../agents/roomlerd/src/signaling.rs#L7335) |

The word is kept per connection, never read from the stored row, for the reason
`ssh-grant-ack` is: after a rollback the row still promises what the running
agent does not do.

**An org can require SYSTEM.** With `exec_require_system` on (workspace
Settings, `PUT /api/tenant/{tid}/exec-settings`), a Windows command that cannot
take the SYSTEM path is refused as `system_required` instead of running as the
signed-in user.

Every `exec_audit` row that ran records the server's own routing decision as
`ran_as`: `system` or `console_user` through the service, `console_user` for a
Linux or macOS daemon told to drop to the person at its screen (FR-97 P5a),
`worker` otherwise. So does the row of a call that ended with its caller's
access after it was sent ([above](#a-call-in-flight-ends-with-its-callers-access-fr-163)).
That is what the audit view shows. The result the caller gets carries the
device's claim instead, and only the service makes one: a worker's answer has
no `ran_as`. The audit row is authoritative.

There is no command blocklist. A blocklist on a root shell is false security
and trivially bypassed; the real mitigations are the four gates, the audit
trail, and the existing watchdog + SCM auto-restart if someone stops the
service out from under themselves.

## Bounds

Server-clamped, then re-enforced agent-side so a forged frame can't ask for an
unbounded run (`models::exec_limits`):

- timeout: 30 s default, 300 s max — the agent answers its own timeout
- output: 256 KiB default, 1 MiB max, **combined** across both streams, with an
  explicit `truncated` flag
- 4 concurrent commands per device; beyond that it refuses rather than queues
  (a caller on a deadline wants a fast "busy", not a slow timeout)
- no stdin, no interactivity, no streaming — **on this wire**. The engine has a
  streaming entry point beside `run_fed`, `ExecEngine::run_streamed` (FR-89),
  with no ceiling and no wall clock; Roomler SSH's `ssh <node> 'cmd'` uses it
  ([`roomler-ssh.md`](roomler-ssh.md) §3). `rc:rpc.exec` keeps every bound
  above, because its answer is one persisted `exec_audit` row, and the two
  paths share the identity model, the permit, the redactor and the tree kill —
  only the shape of the output differs.
- ⚠️ **A command can outlive its answer, and the daemon's stop must not wait
  for it** (#2718). On Windows, tokio reads a command's stdout and stderr
  through its blocking pool, and a read stays in flight until every holder of
  the pipe is gone. That includes a process the command started and left
  running, such as `roomlerd self-update`'s installer and watcher, or
  `start /b`. Dropping the runtime waited on such a read with no end. Under a
  service stop that meant the host's 8 s budget and then a terminate, on every
  exec-driven update. Under the daemon's own restart it meant 71.6 s offline,
  measured, until the watchdog forced `exit(2)`. The daemon now shuts its runtime down
  within `runtime_exit::SHUTDOWN_BUDGET` (3 s) and logs `runtime shut down at
  its budget` when it leaves such a read behind. A command here runs in no job,
  on purpose: it has to outlive the daemon it stopped. On Linux and macOS a stop
  leaves its programs alone for the same reason (#5457). A Roomler SSH command is the
  opposite ([`roomler-ssh.md`](roomler-ssh.md) § What outlives a session).

Output is swept for the agent token(s), `Bearer …` headers and JWT-shaped
strings **before it leaves the host** — results are persisted in `exec_audit`
for 90 days, so a secret a command happens to echo would otherwise long outlive
the session.

## Audit

`exec_audit`, 90-day TTL, one row per **attempt** — including refusals. A
denied exec is the interesting one: without the row, someone probing which
devices will run things for them leaves no trace. Rows carry the caller, the
device, the origin device (CLI leg), the command, the deny reason if any,
a capped output sample, and a SHA-256 of the full redacted output so a
truncated sample still ties to what ran.

A row is bounded, whatever the request carried. The device still receives the
whole command; only the record of it is cut.

| Field | What the row keeps | Anchor |
|---|---|---|
| `command` | the first 4,096 bytes, cut on a character boundary (`COMMAND_BYTES`) | `crates/remote_control/src/models.rs:6240` |
| `command_bytes` | the whole command's length in bytes: more than `command`'s own when the row keeps only its start | `note_command`, `crates/modules/fleet/src/agent_exec.rs:862` |
| `command_sha256` | the SHA-256 of the whole command, so a cut command still ties to what was asked | `command_record`, `agent_exec.rs:871` |
| `shell` | at most 64 bytes (`SHELL_BYTES`); every shell a device runs is a short word | `models.rs:6244` |
| `output_sample`, `output_sha256`, `output_bytes` | the first 4,096 bytes of the redacted output, its hash and its length | `agent_exec.rs:581` |
| `request_id` | the server's own id; on a SYSTEM service's refused claim, the path's id cut to 64 bytes (`REQUEST_ID_BYTES`) | `crates/modules/fleet/src/exec_service.rs:368` |

A row written before `command_bytes` and `command_sha256` keeps its command
whole and reads `command_bytes: 0` with no hash.

How often a refusal is recorded depends on the leg:

```mermaid
flowchart TD
    A["dispatch: the gates decide"] -->|passed| W["write the row"]
    A -->|refused| L{"the leg"}
    L -->|"HTTP, a person's session"| W
    L -->|"CLI, a device's rc:rpc.request"| O{"the origin's first refusal<br/>in this 60 s window?"}
    O -->|yes| W
    O -->|no| N["no row, and the frame is still answered"]
```

- **Every request that passes the gates writes its row**, as before, the ones
  that end offline, unsupported or with access ended included. The
  per-(caller, device) ceiling (`exec_limits::RATE_LIMIT_PER_MINUTE`, 30 a
  minute) bounds how many there are.
- **A refusal at the gates on the HTTP leg writes its row**, each time.
- **A refusal at the gates on the CLI leg writes one row per origin device per
  60 s window**, the origin's first of the window (`CLI_REFUSAL_WINDOW`,
  `agent_exec.rs:97`; `refusal_row_due`, `:883`). The key is the origin its
  socket authenticated, never anything in the frame. Every inbound frame is a
  task of its own (`crates/modules/fleet/src/socket.rs:795`), so without the
  window each refused frame wrote a row. The decision is made in memory
  (`FleetState::exec_cli_refusal_audited`, `crates/modules/fleet/src/lib.rs:172`)
  before the write (`agent_exec.rs:640`), so a refusal past the first costs
  no write, and its log line is at `debug`. The update push's CLI leg keeps
  its `rate_limited` row the same way
  ([The gates, in order](#the-gates-in-order)).
- The window is per pod, like the exec ceiling: tenant affinity keeps an
  origin's socket on one. A pod remembers at most 50,000 origins in a window
  (`CLI_REFUSAL_AUDIT_MAX_KEYS`, `agent_exec.rs:103`), and a refusal from one it cannot
  remember writes no row.

## Using it

### CLI

```bash
roomler exec winhost-a -- Get-NetRoute -AddressFamily IPv4
roomler exec devbox --shell pwsh --timeout 60 -- Get-NetAdapter
roomler exec winhost-a --json -- ipconfig /all
roomler exec "Office PC" -- hostname      # a dashboard display name works too

# canned evidence bundles
roomler diag host winhost-a
roomler diag pair DEVBOX winhost-a
```

The command reaches the device's shell as it was sent, whoever it runs as: its
quotes, spaces and backslashes included. Windows hands a program one line, which
PowerShell and `cmd /C` read by two rules, so each gets its own form
(`shell_argument`, `agents/roomlerd/src/exec.rs:608`): PowerShell one argument
with the quotes in it escaped, `cmd` the text between two quotes, of which it runs
the first line only. Up to 0.4.256 a double quote broke a PowerShell command that ran
as the signed-in person, and a `--shell cmd` command under any account. The shell you
type in reads quotes too, so give the command as one argument, from bash or PowerShell 7:
`roomler exec devbox -- 'Write-Output "two  spaces"'`. Windows PowerShell 5.1 drops the
double quotes in an argument before `roomler` starts, so there each one is `\"`:
`roomler exec devbox -- 'Write-Output \"two  spaces\"'`.

Exit status mirrors the remote command's, so `roomler exec` composes in a
script: a refusal or failure is non-zero here too, never a silent 0.

The target is a device name or a hex agent id, resolved by the server within
the caller's org (`crates/modules/fleet/src/socket.rs:1662` `resolve_exec_target`:
hex id → exact name → case-insensitive name). A dashboard **display name** is
turned into the hex id by the CLI before the request leaves — only when no
device name matches it, and refused when two devices share it
(`docs/device-naming.md` § Display names on the command line). The server never
sees a display name and gates the hex id exactly as it would a typed one.

The diagnostic bundles live in the **CLI**, not the agent, so a new probe is a
CLI release rather than a fleet-wide agent rollout. That inversion is the whole
argument for shipping free-form exec before a typed verb catalog.

### Web UI

- **Device console** — device menu → Diagnostics → *Device console*
- **Execution policy** — device menu → Access → *Execution policy*
- **Org switch + audit** — workspace Settings

### What an owner should know first

A command can run as the account with the most rights on the device: SYSTEM on
Windows, root on Linux and on a Mac ([Who runs the command](#who-runs-the-command)).

- **Security software on the device judges such commands, and it decides, not
  Roomler.** It can stop the command. It can also end the Roomler daemon that ran
  it, and then remote desktop, SSH and the private network of that device are gone
  until the daemon starts again.
- **Two kinds of command are stopped most**: one that compiles code on the device,
  and one that carries encoded text in place of a command that can be read.
- **Use plain commands, and scripts that are files.** Whoever looks after the device
  can then read what ran, before it runs and afterwards.
- **Whether a device trusts Roomler is its owner's decision.** Roomler changes no
  setting of security software. On a device that somebody else looks after, ask
  them before you run a command as SYSTEM or root.

### When a daemon ended without a word

A daemon that is asked to stop says so, and so does one that leaves by its own
choice. Where the last run did neither, the next start says it: once in the log, and
in `roomler status` for as long as that start runs (#5554):

```
  last run    ENDED WITHOUT A WORD: nobody had asked it to stop, and it left no crash record (between 2026-12-31 07:50:47Z and 2026-12-31 07:50:55Z). The last roomler exec command: <id> at 2026-12-31 07:50:46Z (the audit says what it was)
```

```mermaid
flowchart TD
    A["a start reads last-run.json,<br/>the note of the run before it"] --> B{"a note of the run<br/>directly before?"}
    B -->|"no, or nobody can tell"| U["says nothing"]
    B -->|yes| C{"its own word, or the service's,<br/>that it left in order?"}
    C -->|yes| U
    C -->|no| D{"did the computer restart?"}
    D -->|yes| U
    D -->|no| E{"a crash record of it?"}
    E -->|yes| F["CRASHED, or ENDED UNEXPECTEDLY<br/>where only the service saw it"]
    E -->|no| G["ENDED WITHOUT A WORD"]
```

- ⚠️ **The line names no cause.** A program that was ended from outside, a crash too
  hard to leave a record and a computer out of memory look the same from the next
  start. The last command is the last one, not the reason.
- **The id is the audit's `request_id`** ([Audit](#audit)): there stand the command and
  who asked for it. The line has neither, because every account of the device can read
  the status.
- **Only `roomler exec` commands are in it**, from the command line, the web or a
  bundle. What ran in an SSH session is not.
- **A command's id is on the disk before the command starts**, so a command that ends
  its daemon is named too. It waits for that at most half a second
  (`EXEC_WAIT`, `agents/roomlerd/src/last_run.rs:69`): on a disk that does not answer,
  each command starts that much later and may be missing from the line.
- **The first start of a release that keeps the note says nothing**, and neither does
  one after an older release ran in between.

The note changes no decision: crashes are counted, and a release is taken back, by
the bookkeeping of
[remote-control.md §19.2](remote-control.md#192-update-path-hardening-0151).

### Turning it on for a device

```
1. org owner:   Settings → allow remote command execution
2. fleet admin: device → Execution policy → accept remote commands
3. on the box:  roomler config set exec_enabled true
                (then restart the Roomler service)
4. role admin:  grant EXEC_DEVICE to whoever should be able to run things
```

Steps 1–2 and 4 are server-side; step 3 must be done by someone with access to
the machine, on purpose.

## The update leg: `roomler update push` (FR-168)

The update push has two roads. The web road is the devices page's *Update* button
(`POST …/agent/{aid}/update`, `POST …/agent/update`; [installation.md](installation.md#an-operators-push-and-its-deadline-fr-156-p2a)).
The CLI road is `roomler update push`, built on `roomler exec`'s leg: the root
CLI asks its own daemon over the LocalAPI, and the daemon asks the server over
its control socket, so the CLI holds no user credential. A release script on a
fleet host can then push the release's devices with nothing but root.

```mermaid
sequenceDiagram
    autonumber
    participant C as roomler (root CLI)
    participant D as roomlerd on the origin
    participant S as Server (fleet)
    participant T as Target roomlerd
    C->>D: LocalAPI UpdatePush {targets, pin} (system socket only)
    D->>S: rc:update.request over its control socket
    S->>S: switch, rate, size, pin grammar, origin live, owner holds MANAGE_AGENTS, origin flagged
    Note over S: a request refused here leaves ONE row naming it
    S->>S: resolve every named target live in this org (ids in one read, names against one listing)
    S->>S: decide each: self alone, pin, already on the pin (up_to_date), FR-67 P7, live-work rule
    S->>S: every row in ONE write, refusals decided, pushes not_delivered pending (BEFORE any send)
    loop each pushed target
        S->>T: rc:agent.update, deadline 25200 s, one push_id
    end
    S->>S: ONE presence read for the undelivered, then the rows completed, one write per outcome
    S-->>D: rc:update.response, one result a target
    D-->>C: the rows, and exit 1 unless every target was pushed
```

| Tag | Direction | Purpose |
|-----|-----------|---------|
| `rc:update.request` | agent → server | the `roomler update push` leg (`ClientMsg::UpdateRequest`, `crates/remote_control/src/signaling.rs:889`) |
| `rc:update.response` | server → agent | its answer: a request's refusal, or one row a target (`ServerMsg::UpdateResponse`, `:3246`) |

A server older than FR-168 drops the request it does not know, and the daemon's
call ends after 60 s with "it may predate `roomler update push`"
(`agents/roomlerd/src/localapi_state.rs:2498`). The leg needs no capability gate
in the other direction: the origin asks, and only a daemon that knows the verb
sends it.

### The gates, in order

The leg is `handle_request` (`crates/modules/fleet/src/update_push.rs:934`),
spawned from the origin's read loop (`crates/modules/fleet/src/socket.rs:820`).
`tenant_id` and the origin are the authenticated socket's, never the frame's.

| # | Gate | Refusal | Rows written | Anchor |
|---|---|---|---|---|
| 0 | The LocalAPI caller: `person_may` answers false, as for `ExecRemote`, so only the system socket (root, SYSTEM, the daemon's administrators) reaches the verb | an `Error` on the pipe | none (the server never hears it) | `crates/localapi/src/lib.rs:4179` |
| 1 | `rc.update_request` (`ROOMLER__RC__UPDATE_REQUEST`), **off** by default | `disabled` | none | `update_push.rs:946` |
| 2 | One request per origin per 60 s (`REQUEST_WINDOW`, `:98`), charged before anything in the request is read, keyed by the socket's own origin | `rate_limited` | one per origin per window, however many frames (`RequestLimiter`, `:117`) | `:964` |
| 3a | At most 1,000 named targets as sent (`MAX_TARGETS`, `:101`), the bulk route's page | `too_many_targets` | one | `:980` |
| 3b | The pin in the release grammar `(agent-)?v?N.N.N(-rc.N)?`, ASCII digits, at most 32 characters (`is_release_tag`, `:171`), then normalized once to its canonical release tag `agent-vN.N.N[-rc.N]` (`canonical_release_tag`, `:201`): `0.4.251`, `v0.4.251`, `agent-0.4.251` and `agent-v0.4.251` all go on as `agent-v0.4.251`. The ordering checks, every row after this gate and the frame carry that one form, because a device looks a pinned release up by its exact tag (FR-168's field read: a bare `0.4.251` was delivered, then dropped) | `pin_unordered` | one | `:997` |
| 4 | The origin LIVE in the socket's org (`find_live_in_tenant`) | `origin_not_allowed` | one | `:1007` |
| 5 | The origin's owner a member holding `MANAGE_AGENTS` there, read now (FR-163: an owner who left is no principal; a failed read admits nothing) | `forbidden` | one | `:1029` |
| 6 | The origin's flag, `Agent.cli_origin.update_push` (off by default) | `origin_not_allowed` | one | `:1049` |
| 7a | Each target, named by hex id or name and resolved live within the org as `resolve_exec_target` resolves one, the request's ids in one read and its names against one listing (`resolve_all`, `:465`); a foreign id or name is not found | `not_found` | one, `target_named` only | `:1077` |
| 7b | The origin itself only as the request's only target: its daemon restarts under the caller | `self_not_alone` | one | `target_refusal`, `:371` |
| 7c | The pin, as its canonical release tag (3b): FR-2's guard with no `force`, and stricter: a pin or a device version `release_ord` cannot order is refused | `pin_downgrade`, `pin_unordered` | one | `cli_pin_refusal`, `:260` |
| 7d | **A pin the device already runs** (since 2026-12-21, the operator's ruling): the pin's release tag ordered equal to the device's reported version by `release_ord`, so `0.4.251`, `v0.4.251` and `agent-v0.4.251` all equal a reported `0.4.251`, and an `-rc.N` pin only the same rc. A daemon takes a pinned push without its own up-to-date check and installs the same release again, a restart. Not a refusal: nothing is sent, so the device's word and the live-work rule below do not apply | `up_to_date`, nothing sent | one, `refused_code: up_to_date`, decided when written | `pin_up_to_date`, `:315`; called at `:388` |
| 7e | The device's own word (FR-67 P7's `device_refusal`); `held_back` (#5125) only for a request with no pin, while the newest release the server knows is the one the device leaves alone. Its reason names the way out at the device, and the same push with a pin only where 7f would let that through | `primary_org`, `auto_update_off`, `held_back` | one | `:392` |
| 7f | **The live-work rule**: `rc.update_wait` on **and** the target advertises `update-wait` (equality) | `would_cut`, nothing sent | one | `live_work_refusal`, `:334` |

A request refused as a whole (gates 2 to 6) resolves no target, so it writes
**one** row naming the request: `target_named` reads `(N named) a, b, …`, cut
at 128 characters (`CliRequest::whole`, `:891`). A row a name held only the
caller's strings, up to 1,000 for one frame of any enrolled device. Every gate
after the rate runs at most once per origin per window, so the rate bounds what
a request can write. Nothing a frame carries reaches a row or a log line
unbounded: the request id is cut to 64 characters (the answer echoes it cut too;
a daemon's are 24), a name to 128, a pin to 32.

A device named twice (by id and by name) is pushed and answered once. A pushed
target gets the periodic budget as its deadline, 7 × 3600 s, always
(`CLI_PUSH_DEADLINE_SECS`, `:106`; the spec's D2): a CLI push is never harsher
than the device's own updater, only sooner when the device is idle. One
`push_id` a request.

**A target already on the pin (7d)** is sent nothing, and its result reads
`refused: "up_to_date"` with a `reason` that names the version (`this device
already runs 0.4.251, the pinned release agent-v0.4.251: there is nothing to
install, so nothing was sent`), `delivered: false`, and no `push_id`,
`deadline_secs` or `not_delivered`. It is not a refusal. The code rides
`refused` because that is the field a 0.4.251 CLI prints: the daemon copies the
wire row onto the LocalAPI's row field by field (`row_for_cli`,
`agents/roomlerd/src/update_push.rs:77`), so a field the server added would
never reach that CLI, which prints the row as `refused (up_to_date): …` and
exits 1, as for any target it did not push. `self_not_alone` still comes before
it, being a rule about the request's shape that answers the same whatever the
versions, and so do the pin's own refusals, which it needs. The request's log
line counts these targets apart, `up_to_date` beside `delivered` and `refused`
(`crates/modules/fleet/src/update_push.rs:1156`). An unpinned push is unchanged:
the device answers `up_to_date` itself, in its `update_wait` word. The web
routes are unchanged too: FR-2 lets an equal pin through there as a re-install,
beside their `force`.

No permission bit is added. The right is `MANAGE_AGENTS`, the one the web
route asks, so `no_managed_role_below_administrator_seeds_a_root_shell`
(`crates/db/src/models/role.rs:440`) is untouched
([permissions.md §6](permissions.md#6--permission-bits-that-are-deliberately-not-implied)).

### The origin flag

`PUT /api/tenant/{tid}/agent/{aid}/cli-origin` with `{"update_push": bool}`
(`set_cli_origin`, `update_push.rs:1201`). `MANAGE_AGENTS`, decided before the
body and the id are read; the device is loaded live within the org, so a
foreign id is 404. An absent field leaves the stored value. The device page
sets it from the device menu, *Update push from this device*
(`ui/src/components/admin/CliOriginDialog.vue`), with a warning that is
stronger when the device's stored install scope is not `system`. The scope is
the device's own claim at enrollment (FR-102 P3) and the hello carries none, so
the route warns and never refuses. The flag reads back on the device as
`cli_origin` (absent while off).

### The record: `update_audit`

One row per target per attempt, from both roads, refusals included, and one
row for a CLI request refused as a whole ([data-model.md](data-model.md)).
Every row of a request is written in **one** write **before** any frame is
sent, a push's with `not_delivered: "pending"`, then the frames go, then one
presence read finds where the undelivered devices are, and the pending rows are
completed, one write per outcome (`push_all`, `update_push.rs:530`). So a
push that left no row cannot happen even when the pod dies between the two
writes, and a request of 1,000 targets costs a handful of round trips, not
several thousand. A row still `pending` is such a death. The web routes write
theirs the same way (`crates/modules/fleet/src/agent.rs:2570`, `:2725`), with
the admin as `caller` and the request's `force`; their rows keep at most 32
characters of the pin, as the CLI's do. Both web routes send a pin in the
release grammar as its canonical release tag too (`web_pin`,
`update_push.rs:225`), before their FR-2 guard, their rows and the frame; a
pin outside the grammar goes as asked, for an admin's judgement.

| Field | Says |
|---|---|
| `road` | `web` or `cli` |
| `caller` | the admin (web), or the origin's owner (cli); absent when the origin was not live |
| `origin_agent_id`, `request_id` | the CLI's origin and its request (the id cut to 64 characters) |
| `target`, `target_named` | the resolved device; what the CLI named (clamped to 128 characters), or, on a request refused as a whole, `(N named) a, b, …` |
| `pin`, `force`, `deadline_secs`, `push_id` | the push as sent |
| `delivered`, `not_delivered`, `waits` | the send: `not_delivered` is `offline` (no pod holds the device's presence) or `other_pod` (one does, not this one: a roll's window, so a script retries after 60 s) |
| `refused_code` | the refusal, when refused; on the CLI road, `up_to_date` for a target already on the pin (7d): nothing sent, so the row is decided when written, never `pending` (`UpdateAuditEvent::UP_TO_DATE`, `crates/db/src/models/update_audit.rs:108`) |

`rc.update_audit` (`ROOMLER__RC__UPDATE_AUDIT`, on) off writes no row on
either road. The rows read through `GET /api/tenant/{tid}/update-audit`
(`MANAGE_AGENTS`; filters `agent_id`, `push_id`, `road`, `origin_agent_id`;
newest first; `audit`, `update_push.rs:1334`, which decides its gate before it reads its query, so a caller the gate refuses is never told about the query).

### The word a script reads

A device that waits reports its `update_wait` word in its caps (FR-156 P2b).
`roomler devices --json` carries each row's word, `waiting` with what it waits
for and until when, then `installing`, `done`, `up_to_date`, `dropped`,
`held_back` or `waits_for_restart`
([update-outcome.md](update-outcome.md#11-a-release-that-is-installed-and-waits-for-its-file-5132)), but
only to a flagged origin (`crates/api/src/routes/agent_self.rs:231`): the word
names a peer's live work, which only a push's origin needs. The rows are the
ones the origin's netmap carries, and always its own. The daemon serves the
words on its system socket only: the person socket's `person_view` drops them
from every row (`crates/localapi/src/lib.rs:4235`), so `roomler devices` run
by the person at a flagged device lists no peer's live work.

### Using it

```bash
sudo roomler update push winhost-a build-box
sudo roomler update push winhost-a --pin 0.4.251 --json   # sent as agent-v0.4.251
sudo roomler devices --json        # each pushed row's update_wait word
```

One line a target: `pushed, waits for its live work (deadline 25200s, push …)`,
`not delivered: offline`, or `refused (<code>): <reason>`; a target already on
the pin reads `refused (up_to_date): this device already runs …` (7d), and was
sent nothing. The exit status is 1 unless every target was pushed, so a release
script that pins the fleet reads `--json` and takes `up_to_date` as current, not
as a failure. Targets go to the server as typed; a
dashboard display name is not translated (`agents/roomler-cli/src/localclient.rs:1093`).

Turning it on:

```
1. operator:    ROOMLER__RC__UPDATE_REQUEST=true on the server
2. fleet admin: device menu → Update push from this device, on the release host
3. on the box:  sudo roomler update push <devices>
```

## Deferred

- **Overlay-direct transport.** `serve_connection` over `NsTcpStream` on a
  netstack port, with server-minted grants pushed to the target (the
  `OverlayRelayGrant` pattern), so there is no key distribution. Adds P2P
  latency and server-independence.
- **Typed verb catalog.** Native cross-platform `NetDiag` / `LogGrep` /
  `FirewallRules` verbs promoted from whichever shell bundles prove themselves,
  plus exposing the existing `status` / `peers` / `ping` / `config` /
  `tail-log` LocalAPI verbs remotely.
- Output streaming **on the RPC wire** (the engine
  itself streams for Roomler SSH since FR-89; the `rc:rpc.result` row and its
  audit sample would need a different shape), scheduled probes, and an
  `exec_policies` selector collection shaped like `overlay_policies`.
