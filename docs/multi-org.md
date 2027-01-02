# Multi-org devices, multi-user remote control, cross-org notifications

One machine enrolled in N organisations. N people controlling one host at the
same time. Events from every org reaching a user regardless of which org their
UI is parked on.

This document is the map of that program: what shipped, how the pieces fit,
what an operator has to do, how it fails, and what is still open. It assumes
familiarity with [`remote-control.md`](remote-control.md) (the RC subsystem)
and [`overlay-communication.md`](overlay-communication.md) (the mesh).

---

## 1. The problem

Before this work a roomler device was enrolled in exactly **one** org: one
config identity, one agent JWT, one WS, one overlay identity. Three
consequences, each of which real deployments hit:

1. **A contractor's laptop can't be in two fleets.** Re-enrolling REBOUND the
   config to the new org and silently evicted the old one.
2. **Two people can't work on one host.** The agent pinned
   `max_simultaneous_sessions` to 1, and five latent single-session
   assumptions made anything else unsafe.
3. **A user in three orgs sees events from one.** The UI fetches rooms,
   unread counts and device presence for the ACTIVE tenant only, so an alert
   from another org was invisible until you switched to it.

And underneath all three: **every tenant's overlay shares
`100.64.0.0/10`**, with each network's host cursor seeded at 1. Tenant A's
`100.64.0.7` and tenant B's `100.64.0.7` are literally the same address. That
is harmless while a daemon carries one org and fatal the moment it carries
two — one interface, one routing table, two claimants for the same `/32`.

## 2. Topology: ONE multi-tenant daemon

The alternative — N side-by-side installs — is structurally blocked, and it is
worth recording why so nobody re-proposes it:

- the TUN adapter has a fixed name and GUID, and the rc.279 adapter sweep
  pnputil-removes any non-Up `^roomler` adapter — sibling daemons delete each
  other's interfaces;
- two on-link `/10`s on one host are ambiguous, and each daemon's route guard
  purges what the other installs (a purge war);
- the LocalAPI pipe (`\\.\pipe\roomler`) is a singleton, as are the SCM
  service name and the scheduled-task name;
- exit-node split-defaults, NRPT DNS steering and WFP rules are all
  host-global;
- the updater is per-machine.

So: **one daemon, many orgs**. Everything below follows from that.

### The machine's guard: one daemon per machine, enforced (#4280)

A `roomlerd run` takes a guard that belongs to the machine, not to its config, before anything
above: before the start's purge of the overlay's routes, the LocalAPI pipe and the first connect
(`start_gate`, `agents/roomlerd/src/app.rs:4427`; the guard is
`agents/roomlerd/src/machine_guard.rs`). A run that finds it held leaves there, whatever config it
loaded and elevated or not, and marks, saves and counts nothing.

| | Windows | Linux | macOS |
|---|---|---|---|
| Who holds it | SYSTEM, or an elevated administrator | root | root |
| An unprivileged run | reads whether it is held, and never creates it | takes none | takes none: the screen worker is a second run on purpose |
| A run that finds it held leaves with | 8 | 8 | 0 |

- **Only a privileged daemon can hold the machine's guard; an unprivileged start can check for it
  but never creates it.** It is keyed by the overlay interface's name, and it is held only while its
  owner lives, so a holder that ends, a crash included, leaves it free.
- On Windows only SYSTEM and Administrators, at high integrity, can take it or change it; any other
  signed-in account can only read whether it is held. On Linux and macOS it is the kernel's lock on
  a 0600 file in the root daemon's own folder, `/var/run/roomler`.
- **The first privileged holder stays.** A start under a supervisor (the service host, the per-user
  task's launcher, systemd, launchd) waits up to 30 s for the guard, because its holder is most
  likely its own predecessor, still exiting; any other start leaves at once.
- **Every supervisor reads the code as "leave"** (`daemon_error::machine_held_exit_code`): systemd
  does not restart on 8 (`RestartPreventExitStatus=7 8`), the per-user task's launcher stays down
  on 8 (`agents/roomlerdw/src/ends.rs`), launchd leaves a clean exit alone, and the Windows service
  host stops instead of respawning, unless its reaper ended a predecessor of its own.
- The service host's worker hand-off has two covers: the bounded wait, and that reaper, which ends
  this host's own predecessor that outlived the wait and then respawns the worker
  ([remote-control.md §19.8.9](remote-control.md#1989-a-worker-its-host-left-behind-2465)). If an
  elevated console `roomlerd run` holds the guard when the service's worker starts, the worker
  leaves with 8 and the host stops the service until a reboot or a manual start.
- **The service's own SYSTEM worker is decided by the guard alone** (#4403): it holds the
  machine's guard, which already makes it the only privileged daemon on the machine, so the
  config's single-instance lock no longer decides whether that worker runs, and the worker still
  takes the lock, so every other start finds it as before (`config_lock`,
  `agents/roomlerd/src/app.rs:4491`; the rule is `machine_guard::relaxes_config_lock`).
- A start that can neither take nor read the guard runs without it and logs
  `machine guard unavailable; running without it` at WARN: a machine left with no daemon is the one
  answer the guard must never give.
- A daemon that runs unprivileged holds no guard, so a privileged start beside it still runs. That
  is a per-user install's daemon on Linux, and two daemons on Windows: every per-user install's,
  because its scheduled task runs at `LeastPrivilege` (`agents/roomlerd/src/service.rs:1606`), and
  the service's user-context worker whenever the service starts it with the person's standard
  rights: a standard user, `ROOMLERD_ELEVATE_WORKER=0`, or SystemContext waiting for a machine
  enrollment (`user_arm_elevates`, `agents/roomlerd/src/win_service/supervisor.rs:1089`). None of
  them can create the overlay interface: an unprivileged process cannot create a WireGuard TUN
  ([vmtest.md](vmtest.md)); on Windows `WintunCreateAdapter` is a privileged device install
  (`supervisor.rs:448`), and the service's optional `netd` child hosts nothing yet.

---

## 3. P1 — the foundation: `[[orgs]]` (shipped, #313)

The config's scalar identity stays the **primary** enrollment — a pre-multi-org
binary keeps serving it and never reads the new table, which is what makes an
MSI rollback safe. Additional enrollments live in an `[[orgs]]` array:

```toml
# primary (scalar, unchanged)
server_url  = "https://roomler.ai"
agent_token = "…"
agent_id    = "…"
tenant_id   = "…"

[[orgs]]
label        = "acme"
server_url   = "https://roomler.ai"
agent_token  = "…"
agent_id     = "…"
tenant_id    = "…"
enabled      = true
overlay_mode = "off"          # off | netstack | tun — P1 forces secondaries off
```

**Enrollment dispatch** (`apply_enrollment`):

| Case | Behaviour |
|---|---|
| same `(server, tenant)` | refreshes in place, keeping operator state |
| a NEW `(server, tenant)` | **appends** a secondary org with a freshly **minted** WG key |
| `--replace` | the legacy rebind, for when you really do mean "move this box" |
| an **ephemeral** answer that would append a secondary or refresh one | **refused** (#4352): the config is not written, and a row the enrollment made is removed again with the answer's own token ([ephemeral-nodes.md](ephemeral-nodes.md#a-second-organization-is-never-ephemeral-4352)) |

**An ephemeral key cannot add an organization.** An `[[orgs]]` entry has no
`ephemeral`, and a stop removes only the row its run started as, so nothing
would ever remove the row of an ephemeral secondary. To add an org, join it
with a standard enrollment token; to run as an ephemeral device of an org,
enroll it as the primary of a config of its own. The primary itself takes an
ephemeral answer as before.

The fresh key mint is a security property, not an optimisation: copying the
primary's WG public key into a second org would let two orgs correlate the
same device by pubkey. `machine_id` IS reused across orgs — the server dedupes
per `{tenant_id, machine_id}`, so every org sees the same fingerprint and a
re-enroll finds the existing row.

CLI: `roomler org ls | rm | enable | disable | set-primary`, `enroll --label`,
`re-enroll --org <label>` (with a same-tenant guard).

**`org set-primary <label> [--demoted-label <name>]`** swaps a secondary into
the primary slot. Do this when the organization that should manage the machine
is not its primary. The primary drives the machine-wide effects:
- **the self-updater:** an `rc:agent.update` ("Update" or "Update all" in a
  secondary org's dashboard) is ignored, with a WARN. Since FR-67 P7 that
  dashboard says so before the click, and the server refuses the push with
  `primary_org` instead of counting it delivered;
- **attention sentinels;**
- **declared tunnel routes.**

The demoted primary moves into `[[orgs]]` under `--demoted-label`, or else under
the promoted org's old label. The change applies at the next daemon start.

⚠️ **Each enrollment keeps its place on the mesh where that maps exactly**
(#2540). Before this, a swap took both off, which multi-org P1 did on purpose
"until P2's per-org overlay lands". P2 landed, and a swap run to fix updates
then cost a two-org host its mesh path, measured on 2026-10-19.

| Before | After the swap | Why |
|---|---|---|
| the promoted secondary was `tun` | the new primary is **on** (its own OS TUN) | it already ran an OS TUN on this host |
| the promoted secondary was `netstack` | the new primary is **off** | a primary's netstack is the env key `ROOMLERD_OVERLAY_NETSTACK_SOCKS`, which `overlay_multi_org` overrides; config cannot express it |
| the old primary was on, with `overlay_multi_org`, on the same control plane | the demoted entry is **`tun`** | it ran its own OS TUN; a `tun` org needs the primary's control plane |
| the old primary was on, without either | the demoted entry is **off** | `roomlerd org overlay <label> netstack` keeps it on |

The command prints the outcome for each enrollment, with the way back on where
it could not keep one.

⚠️ **An ephemeral primary is never swapped out** (#4370). While the primary
enrollment is ephemeral, `set-primary` refuses, whatever label it is given:
`promote_org_to_primary` checks it before anything else
(`crates/agent-core/src/config.rs:2453-2466`), and the file stays as it was,
since `org_cmd` saves only after its arm succeeds
(`agents/roomlerd/src/app.rs:4065-4072`). The swap would put the ephemeral row
beside another org, which #4352 rules out. An `[[orgs]]` entry has no
`ephemeral`, so the swap would leave:
- **the moved row** in `[[orgs]]`, where the device no longer knows it is
  ephemeral. The restart that applies the swap stops the run that started as
  that row, and when it is an OS stop it removes that row on the server
  ([#4352](ephemeral-nodes.md#a-stop-removes-only-the-row-its-run-started-as-4352))
  while the file still lists it;
- **the promoted org**, a permanent row, marked ephemeral: every later stop
  asks the server to remove it and is refused (403).

The way on is the order the server's 409 gives
([ephemeral-nodes.md](ephemeral-nodes.md#enrolling-again-over-an-existing-config-4331)):
remove the ephemeral row on its Devices page, enroll the machine in that org
again with a standard enrollment token (the config keeps its settings and its
`[[orgs]]`), then run `set-primary` again.

**Known limit: the reverse case is swapped as before.** A permanent primary can
sit beside an `[[orgs]]` entry whose row the server holds as ephemeral: a join
could add one before #4352 refused it. The device cannot tell, since an
`OrgEntry` carries no flag, so `set-primary` promotes that entry and marks the
new primary permanent. No stop removes its row, and the server's reaper, where
it runs, removes it once the device is silent past its deadline. To make it
permanent, remove it on its Devices page and enroll again with a standard
enrollment token.

**Per-org supervisors.** `run_cmd` starts one supervised loop per enabled org.
`OrgCtx` threads the per-enrollment identity through `run` / `connect_once` /
`handle_server_msg`, which buys:

- per-org watchdog pumps and per-org `DOWN_SINCE` outage stamps (this was a
  process-global static — org B reconnecting would erase org A's outage);
- a secondary's goodbye or duplicate-duel terminates **only its own loop**. A
  goodbye (`AgentDeleted` / `PolicyRejected`: the device was removed,
  quarantined or refused there) costs **one WARN per start**, naming the ways
  out: `re-enroll --org <label>`, `org disable <label>` (kept and reversible)
  or `org rm <label>`. The same text is the org's terminal status in
  `roomler status`. ⚠️ The daemon never drops the enrollment itself, because
  `AgentDeleted` also covers a quarantine that an admin can lift (#1750);
- invalid entries are skipped with a surfaced reason, never fatal.

**Primary-only, deliberately:** `rc:agent.update` (a secondary org's admin
must not be able to force-update a shared binary — the ignore is surfaced via
log + a LocalAPI counter), attention sentinels, exit-route purge, and
`process::exit` escalations. The updater polls the primary's server.

⚠️ **The server is told too (FR-67 P7).** Every announcement of an enrollment's
caps carries `update_mode`: `self` (the primary, with its updater on),
`primary_org` (a secondary: the push is ignored) or `off` (auto-update off: the
push is dropped). The server refuses a push the device will not act on: a 409 on
one device, a `refused` row with its `refused_code` in Update all. Before this,
a frame the device ignored had still reached its socket, so the dashboard counted
it delivered. An agent that predates the word is pushed as before.

LocalAPI grew `NodeStatus.orgs` (wire-locked; empty ⇒ omitted, so single-org
daemons stay byte-identical) and `RouteDescriptor.org`.

#### One owner of the loops (#5343)

`OrgLoops` (`agents/roomlerd/src/org_loops.rs`) starts, replaces and stops the
loop of every `[[orgs]]` entry, whether it begins at the daemon's start, with a
join an administrator pushed (`rc:agent.join_org`), or with a change of the
org's network mode, which is pushed the same way.

```mermaid
stateDiagram-v2
    [*] --> Runs: the daemon starts, or a join
    Runs --> Ending: a change (it is told to stop)
    Ending --> Freeing: its peers and its socket are closed
    Freeing --> Runs: the new loop, on the config the change saved
    Runs --> Over: the org refuses the device
    Over --> Runs: the org adds the device again
    Runs --> [*]: the daemon stops
    Ending --> [*]: the daemon stops
```

| Rule | How |
|---|---|
| An org has one loop at most | The next one begins only when the old one has ended and what it held of the network is free (`overlay::end_org`): the overlay runtime, its interface, its SOCKS port and front |
| A change never leaves an org without a loop | The next one is owed from the moment the old one is told to stop. An old loop that does not end is waited for 15 s; it dials no more, and it is not aborted, since a WebRTC peer that is dropped and not closed keeps its sockets |
| Of several changes in a row the last one runs, and it is what the file says | Joins are carried out one at a time in the order their frames came (`org_join::place`), and the loop is ordered before the config's lock is let go |
| The other orgs go on | Each loop has a stop of its own; the primary's loop is not among them, since its end is the daemon's. An interface that goes with the change is a Major network change to `netstate`, as any lost address is, so every org's loop looks once whether its control connection still answers |
| The daemon's stop ends all of them, a replaced one included | `OrgLoops::close` hands their tasks to `runtime_exit::other_loops_end`; nothing starts afterwards |
| An entry that is switched off on the device (`org disable`) gets no loop from a push | The push is saved, and applies when the org is switched on |

The device's row and its overlay address on the server stay what they are: a
change says nothing to the server but a new connection. During it, the org's own
remote sessions, tunnels and mesh are cut for about a second.

Before #5343 only a joined org's loop had a stop. A change to an org that was
there when the daemon started began a second loop beside the first, and the two
replaced each other on the server for as long as the daemon ran: measured on
0.4.271, at 60 s, 61 s, 121 s, 181 s and 301 s after the change. Each time the
org's remote sessions and tunnels were cut, and the org's network followed the
loop that was up, so the change itself did not hold.

---

## 4. P2 — overlay tenant blocks

### 4.1 P2a: forward-compat (shipped rc.301, #314)

Four changes every agent had to carry **before** any tenant could be carved,
because the first renumber would otherwise brick mixed fleets:

- the boot reconciler's keep-set is prefix-aware: it keeps ANY on-link v4
  block inside the CGNAT `/10`. The old literal `100.64.0.0/` match would have
  purged a renumbered tenant's own connected route at every daemon start —
  host-wide mesh blackhole;
- IPAM is bounded by the network's own CIDR (`cidr_max_host`), so a busy
  tenant can never walk into its neighbour's block. Exhaustion is a loud
  error, never an out-of-block lease;
- netmap deltas process **removes before upserts**, and `install_peers`
  reinstalls on a changed `overlay_ip` under a stable key — pre-P2a a
  renumber's `remove(id) + upsert(id, new_ip)` pair netted to "peer gone";
- `dns::configure_os` is gated on `dns_bound` (steering the OS at a resolver
  that never bound `:53` blackholes the magic domain host-wide — NRPT is
  registry-global on Windows).

### 4.2 P2b: the registry + the migration (this phase)

**`overlay_blocks`** is a GLOBAL registry — deliberately not tenant-scoped,
because its whole job is guaranteeing two tenants never hold overlapping
slices of the `/10`.

- The grid is aligned runs of `/22` **slots** (1024 addresses). A block is
  `slot` + `slots` (a power of two, aligned).
- Allocation is **monotonic upward from slot 64 = `100.65.0.0`**. Everything
  below — the whole `100.64.0.0/16` — is reserved for legacy tenants, which
  all start at `100.64.0.1` and grow upward. A carved tenant therefore cannot
  collide with an unmigrated one no matter how many devices the latter leases
  (it would need 65 534 of them to reach slot 64).
- Non-overlap is **structural, not locked**: `slot` is uniquely indexed and
  starts are buddy-aligned, so two concurrent allocations either collide on
  the same slot (the index arbitrates; the loser retries above the winner) or
  claim disjoint ranges. The property is pinned by
  `aligned_starts_are_never_partially_overlapping`.
- Freed blocks are **quarantined, never re-issued**. A device that missed a
  migration (offline, or a stale binary) still believes it holds an address in
  the old range; handing that range to another tenant would give it a live
  neighbour's address. The row stays as the forensic record of who held it.

**Carve-on-create** is `overlay.blocks_enabled`, **default ON since FR-47**.
Setting it to `false` is the kill switch and is still exactly the pre-P2b
behaviour (the DAO then makes zero registry reads). Only a *virgin* network is
carved: re-basing a populated one under live nodes would leave every leased
address outside its own CIDR. Migrating a populated tenant is the renumber
endpoint's job, because only that path rewrites the node rows and cycles the
sockets.

⚠️ It shipped default-**off** for a staged rollout and then simply stayed off,
which quietly made isolation opt-in. Measured on production 2026-08-31: of four
overlay networks, two were still on the shared `100.64.0.0/10` and therefore
**held overlapping addresses** — both seeded at `.1`, so both owned
`100.64.0.1` and `.2`. The two carved networks existed only because someone had
renumbered them by hand. That is the exact collision class this registry was
built to make unrepresentable, surviving because the mechanism that prevents it
was never switched on. Hence the flip: a default that has to be remembered is
not a default.

⚠️ A failed carve does **not** fail the join — `ensure_block` falls back to the
shared `/10` and logs at ERROR with `alert = "overlay_block_carve_failed"`.
That is the right availability trade, but every tenant taking that branch is
seeded at `.1` and so overlaps every other one that did, which is why the
message names the consequence and why a fresh carve WARNs
(`alert = "overlay_block_registry_pressure"`) once the slot cursor passes 80%.

**Config:**

| Key | Env | Default |
|---|---|---|
| `overlay.blocks_enabled` | `ROOMLER__OVERLAY__BLOCKS_ENABLED` | `true` (FR-47; `false` = kill switch) |
| `overlay.block_prefix` | `ROOMLER__OVERLAY__BLOCK_PREFIX` | `22` (1022 devices; 4032 tenants fit) |
| `overlay.block_version_floor` | `ROOMLER__OVERLAY__BLOCK_VERSION_FLOOR` | `0.3.0-rc.301` |
| `overlay.announce` | `ROOMLER__OVERLAY__ANNOUNCE` | `true` (#5600: the other pods hear who joined, left or changed; `false` = kill switch) |
| `overlay.multi_block_enabled` | `ROOMLER__OVERLAY__MULTI_BLOCK_ENABLED` | `false` (FR-47 P5c growth; **a one-way door** — see below) |

#### A join that cannot be given an address (FR-47 P2)

A device the server cannot give an address is **told why**. Before P2 the join path
logged a WARN and returned, so the device waited for a netmap that never came, and a
device without an address looked exactly like an offline one, on the host as much as on
the dashboard.

```mermaid
sequenceDiagram
    participant D as roomlerd (joining)
    participant S as server, network module
    participant N as overlay_networks
    participant C as roomler status
    D->>S: rc:overlay.join (supports_join_refusal = true)
    S->>N: allocate_host(network, ceiling 1022)
    N-->>S: Validation, every ordinal up to 1022 is leased
    Note over S: ERROR overlay.join refused, alert = overlay_join_refused
    S-->>D: rc:overlay.join_refused { address_space_exhausted, detail }
    Note over D: ERROR, no TUN and no netmap, and this reason is not asked again
    C->>D: LocalAPI status
    D-->>C: join_refusal { reason, detail, at_unix, retryable = false }
    Note over C: join REFUSED 17s ago, address_space_exhausted
```

| `reason` | the server sends it when | the device |
|---|---|---|
| `address_space_exhausted` | every ordinal of the block is leased and the pool is empty: `allocate_host` answers `Validation` ([`lease.rs:137-139`](../crates/modules/network/src/overlay/lease.rs#L137-L139)) | does not ask again; an operator has to act |
| `network_unavailable` | the tenant's network row is there and does not decode, or an allocated ordinal falls outside the network's address space | asks again, and seldom: up to 0.4.273 a plain fault of the database is this reason too |
| `store_unavailable` | the database failed at one of the join's steps, or six writes of a fresh node were refused because others had its address or its name (#5580). The words name the step; what the database said is in the server's log only | asks again |
| `key_retired` | the organisation refuses retired keys, and this is one ([overlay-key-rotation.md](overlay-key-rotation.md#retired-keys)) | does not ask again; it is ordered to rotate |
| `unknown` | a reason this build does not know, from a newer server | does not ask again; an operator has to act |

Three ends send nothing, and are a WARN line in the server's log: a removed device (its
goodbye says why), an archived org, and a WireGuard key that another live node has, which
no reason above names.

- **The wire.** `rc:overlay.join_refused { reason, detail }`
  ([`signaling.rs:3753-3759`](../crates/remote_control/src/signaling.rs#L3753-L3759)) goes only to a
  node whose join set `supports_join_refusal`
  ([`signaling.rs:1740`](../crates/remote_control/src/signaling.rs#L1740)). An older node keeps the
  old silence, and the server's ERROR line, `alert = "overlay_join_refused"`
  ([`overlay.rs:316-333`](../crates/modules/network/src/overlay.rs#L316-L333)), is then the only
  trace. The frame is a new top-level variant, which an old agent drops as an unknown
  frame, so it needed no forward-compatible pre-roll.
- **The device.** The daemon hands it to the organisation's overlay runtime, which waits for
  a netmap or runs a mesh already. The runtime logs `overlay: the server REFUSED our join`
  at ERROR and asks again (below).
- **`roomler status`** prints it
  ([`localclient.rs:2754-2771`](../agents/roomler-cli/src/localclient.rs#L2754-L2771)):

  ```
    overlay ip  —
    server      connected
    join        REFUSED 17s ago — address_space_exhausted (retrying will not help; an operator has to act)
                Validation: overlay network 6ae47fa7f8603e6bdfbba607 exhausted: every host ordinal up to 1022 is leased (grow the tenant's block or release unused devices)
  ```

  `server connected` with no overlay address is the shape that used to read as offline.
  The line goes with the next netmap of the same organisation, and the daemon's log keeps
  it. Before #5582 it stayed for the daemon's lifetime: nobody asked again, so it was nearly
  always still true. A daemon that predates the field sends no `join_refusal`
  ([`lib.rs:328`](../crates/localapi/src/lib.rs#L328)), and then nothing is printed, never a
  false "clear". `roomler status --json` carries it as
  `join_refusal { reason, detail, at_unix, retryable, next_try_unix }`, for the primary
  organisation at the top and for each other one in its row of `orgs`.

Field-verified 2026-10-30 on a throwaway stack: FR-47 AC3, reads in
[`fr/FR-47-overlay-multi-block-ipam.md`](fr/FR-47-overlay-multi-block-ipam.md) §8.

#### A join that brought no netmap goes out again (#5582)

A server can be unable to take a join for a moment, above all when its database is away. The
control connection is well all the while, so nobody dials it anew, and a device that asked
once stayed out of the network for hours or days: online, with remote desktop, without an
address. And most of these joins end in **silence**, not in a refusal. Up to 0.4.273 the
server answers nothing when it cannot read the device's row, check its key, find or write
its node, or list its peers. Nor does any server say anything to a device that was removed,
in an archived organisation, or with a key that another live device holds.

So the runtime asks again, on the same connection
([`join_again.rs`](../crates/tunnel-core/src/overlay/runtime/join_again.rs)):

```mermaid
stateDiagram-v2
    [*] --> Out: a join is sent
    Out --> In: a full netmap
    Out --> Refused: store_unavailable or network_unavailable
    Out --> Silent: nothing comes
    Out --> Over: another reason
    Refused --> Out: the wait is over
    Silent --> Out: at once
    In --> Out: a new connection, or another LAN address
    Over --> Out: a new connection
```

| After | The join goes out again in |
|---|---|
| `store_unavailable` | 5 to 15 s, then 10 to 30, 20 to 60, then 60 to 120 s each time |
| no answer | 60 to 90 s from the join, then 90 to 180, then 150 to 300 s each time |
| `network_unavailable` | 150 to 300 s each time |

- **Each wait is a random point of its range.** 500 devices whose joins were refused in the
  same second come back at no more than about 75 joins in any one second, where their first
  joins were 500. That is computed, not measured.
- **The runtime does it, and not the signalling loop.** The runtime sends every join. The
  refusal, the netmap and a new connection (`OverlayEvent::Reattach`) reach it through one
  channel in their order, so a retry cannot race a new connection. A new connection starts
  the count anew, and where there is none the send fails and nothing more is asked for.
- **One join is open at a time.** The server takes a device's frames one after the other,
  and a join holds them up for as long as the database driver waits, 30 s. A silent join is
  given 60 s for that reason.
- **A join that is taken twice changes nothing.** The second one finds the device's live
  node and writes it again: the same address, no second lease, no tombstone, and no entry in
  the ledger of retired keys, since the key is the same. It wipes the public and the relayed
  addresses on the row, as every re-join on a new connection does. So a device that is in
  the mesh already sends them again right behind the join (`rejoin_plan`), and its peers see
  it with its LAN addresses alone in between. A pair that runs keeps its carrier.
- **A silence can be for good**, and the device goes on asking: a server says nothing more to
  an organisation that was archived. That costs the server one join and its reads every 150
  to 300 s for each such device. The log has the first three lines of each reason, then one
  an hour with the count (`times`), and the others at DEBUG, until a netmap comes.
- **An answer that comes late can make one more join go out than it takes.** The device had
  counted that join as not answered and sent another one, and the two cannot be told apart.
  It does no harm, as the next join finds what the last one did.
- **A device of the mesh asks again too.** When its join on a new connection is not taken its
  peers have it as gone, while its own pairs run on.
- **A silence is said after 15 s**, counted from the join and only while its connection
  stands. The next join goes out no earlier for it, and nothing is logged then. An answer
  that comes later takes the line away, or puts a refusal in its place. The timer is there
  only while a join is out, so it wakes no device that has its netmap.
- **A longer outage ends by itself.** While the server waits for its database it answers no
  keepalive either, so a device ends its connection after about 95 s, and its next one
  brings a join. What this section is about are the outages shorter than that.
- **The switch.** `ROOMLERD_OVERLAY_JOIN_AGAIN=0`, read when the runtime starts: no join goes
  out again by itself, as before. The refusal is still shown, and there is no line about a
  join without an answer.

`roomler status` says when the next join goes out, and the desktop app says it in the same
words where the address would be:

```
  overlay ip  —
  server      connected
  join        NO ANSWER 17s ago (Roomler asks again in 58 s)
              the server has not answered this device's request to join the network
```

#### Growth, and the allocator's two races (FR-47 P5c · FR-68)

With `multi_block_enabled` a network that fills its block **grows**: a second
block is appended at the tail of its list (`seq` 1, 2, …), the ordinal space is
the blocks concatenated in `seq` order, so nothing already leased moves — no
renumber, no cycled sockets, no version floor. Each node's netmap carries the
block *it* lives in as `cidr`, which is why a pre-P5d daemon still sizes its
netmask correctly (FR-68 P1 pinned `agent-v0.4.42`'s decoder against a real
grown netmap). It ships **dark** because flipping it is a one-way door for that
database: once any network holds two assigned blocks the one-block-per-network
index can no longer be created, and a boot with the flag back off **refuses**
(`turning_multi_block_off_after_a_grow_fails_the_boot_loudly`). No production
database has walked through it (largest org: 17 devices against 1 022).

The allocator is two halves — `next_free_slot` (the read: the highest `end_slot`
in the registry, rounded up to the block's alignment) and `claim_slot` (the
write, which decides what a `DuplicateKey` means) — so the race between them can
be staged by a test. Two unique indexes can refuse the write, and they mean
different things:

```mermaid
sequenceDiagram
    participant A as tenant A's grow (seq 1)
    participant R as overlay_blocks
    participant B as tenant B's carve
    A->>R: next_free_slot → slot 65
    B->>R: next_free_slot → slot 65 (same highest end)
    B->>R: insert slot 65 — WON
    A->>R: insert slot 65 — DuplicateKey (slot index)
    A->>R: re-read: does A hold an ASSIGNED block at seq 1?
    R-->>A: none → Taken
    A->>R: next_free_slot → slot 66, insert — WON (seq 1)
    Note over A,R: before FR-68 the re-read asked "ANY assigned block of A",<br/>found block 0, and handed it back as the grow's result:<br/>the space never grew and the joiner was refused AddressSpaceExhausted
```

- **`slot` fires** (another tenant won the slot between read and write): the
  re-read of **this position** finds nothing → `Taken` → retry above the winner.
  ⚠️ The re-read is scoped to `seq`, not to the network: a growing network
  holds block 0 by definition, so "any assigned block" was always block 0, and
  a lost race on a grow silently returned it — the joiner it was growing for was
  refused (FR-68 AC3).
- **the per-network guard fires** (a concurrent carve or grow of the *same*
  network won): the re-read finds the winner's row at that position →
  `AlreadyHeld(winner)`. Under single-block the guard is the partial-unique
  `network_id`; under multi-block it is `(network_id, seq)` **unique over
  assigned rows** (`network_id_1_seq_1_assigned`), which replaces the plain read
  index by a one-time `DropIndexIfPresent` — named distinctly so the drop finds
  the legacy index once and the guard never again. Without it two joiners
  tripping one grow inserted twins at position 1, and every ordinal above was
  ambiguous.
- **Renumber against a grown network is refused** — 400 before any read or
  write, dry run included (FR-68 AC4). The route is single-block-shaped end to
  end (one block read, retired, replaced at position 0, every node planned out
  of block 0); against a grown network it would leave two assigned blocks at
  one position and plan block-1 nodes as ordinal-less. A multi-block renumber
  must retire every block and re-plan across the list: FR-47's reconciler.

### 4.3 The renumber runbook

```bash
TID=<tenant hex>;  TOKEN=<admin JWT>

# 1. Pre-flight. `below_floor` MUST be empty; `capacity` must exceed `nodes`.
curl -s -H "Authorization: Bearer $TOKEN" \
  https://roomler.ai/api/tenant/$TID/overlay-block | jq

# 2. Plan. This is the default — it writes NOTHING and consumes no block.
curl -s -X POST -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{}' https://roomler.ai/api/tenant/$TID/overlay-block/renumber | jq '.new_cidr, .moves'

# 3. Apply, during a maintenance window (see the warning below).
curl -s -X POST -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"dry_run":false}' https://roomler.ai/api/tenant/$TID/overlay-block/renumber | jq
```

What the apply does, in order: quarantine the old block → allocate the new one
→ rewrite every live node's `overlay_ip` → reset the network's cursor and clear
its free pool → cycle every agent's WS.

- **Ordinals are preserved** where they fit (`100.64.0.7` → `100.65.0.7`), so
  notes, `known_hosts` entries and dashboards stay readable. Ordinals past the
  new block — or addresses that don't parse under the old CIDR — are
  **compacted** onto the lowest free ordinal. The planner runs preservation as
  a first pass over the whole set, so a compacted node can never steal an
  ordinal a later node would have kept.
- **The version floor** refuses the apply and names the offending devices
  (a dry run still plans, so you can see the damage first). `force: true`
  overrides. Versions are compared numerically — `rc.99` sorts ABOVE `rc.301`
  as a string, which would have waved through exactly the fleet the gate
  exists to stop. An unknown/empty version fails **closed**.
- **The cycle is why this needs a window.** A node's `self_ip` binds once,
  when its overlay session establishes, so nothing short of re-establishing
  the socket makes a live fleet re-bind. The cycle rides the rc-ctrl lane
  (`overlay_cycle`), so it reaches whichever pod owns each socket. Unlike the
  rehome nudge it does **not** refuse a busy agent — a mesh in use has no idle
  moment to wait for.

> ⚠️ **Corp-VPN hosts.** A cycle tears the agent's rc/tunnel/overlay planes for
> seconds. A host behind a strict corporate VPN loses its established direct
> path and cannot re-punch while the VPN client is armed — it comes back
> **relay-locked** until a VPN-off window. Renumber those hosts deliberately.
> See the winhost-a notes in [`overlay-nat-traversal.md`](overlay-nat-traversal.md).

> ⚠️ **Tunnel-client nodes** are not hub-registered, so the server has no cycle
> primitive for them. They are listed in the response under
> `reconnect_required` and pick the new address up on their next reconnect.

### 4.4 P2c: the shared TUN (agent half) — deleted in W7c

> 🗄️ **History.** W7c (overlay v3) deleted the shared-TUN mux and the
> compensation stack around it, once its evidence counters (`mux_nat_rewrites`,
> `restores`, `skip_as_source_flips`) had read zero fleet-wide for 7 days. Every
> org now gets its own adapter ([Per-org TUN adapters](#per-org-tun-adapters-the-only-path-since-w7c),
> `agents/roomlerd/src/overlay.rs:335`). This section records how the mux
> worked, for the history it explains.

One `roomler` adapter, N per-org runtimes. Each org's `OverlayRuntime` gets a
`MuxPort` facade (`tunnel_core::overlay::tun_mux`) that looks exactly like its
own TUN; a single reader pump demuxes the real device's packets by
**destination, longest prefix first**. The demux table needs no netmap
plumbing — it is built from the very calls that install OS routes
(`add_peer_route` `/32`s, `add_cidr_route` subnet routes + exit
split-defaults, plus each org's own block from registration), so the OS table
and the demux table cannot drift. Derived-ULA v6 unmaps to its embedded v4;
non-ULA v6 (an exit client's egress) matches the installed v6 routes.

Enable it (default **off**):

```toml
overlay_multi_org = true          # or: roomler config set overlay_multi_org true

[[orgs]]
label        = "acme"
overlay_mode = "tun"              # + the org's own WG key, minted at enroll-append
```

The gate requires all of: the flag, `overlay_mode = "tun"`, the **same
`server_url` as the primary** (one control plane — the demux is only decidable
against blocks one registry carved), and the org's own WG key. The device
comes up with the first org's address; each later org's self-IP is added to
the adapter (`SystemTun::add_address_sync`), whose assignment carries the
block's connected route.

**Why P2b is the prerequisite:** a legacy `/10` org and any number of
carved-block orgs coexist (longest prefix wins, and carved blocks start above
the legacy reserve) — but **two un-migrated `/10` tenants are undecidable**,
and the mux refuses the second at registration (`AddrInUse`, warn-logged).
That org's overlay withholds until one tenant renumbers (§4.3); the other
orgs' meshes stay up.

Still primary-only, deliberately: **exit-node roles** (split-defaults and the
NRPT "." steer are host-global). A **secondary in netstack mode** runs its own
stack and SOCKS5 front (#2493), on the loopback port its `[[orgs]]` entry
names. It needs neither `overlay_multi_org` nor the primary's control plane,
because it opens no adapter and installs no route. Only the PRIMARY's env-key
netstack still yields to `overlay_multi_org`: with the flag on, the primary
uses its OS TUN regardless of `ROOMLERD_OVERLAY_NETSTACK_SOCKS`.

---

## 4a. Multi-org v2 — the shared carrier plane (`overlay_shared_carrier`, default ON since rc.339)

Historically every org runtime bound its own direct sockets off the SAME
stable port base, deconflicted only by the blind band walk — so which org
held 43648 was a spawn-order race that re-ran on every restart and swapped
ports between orgs (NAT-mapping churn on the org that lost).

With `overlay_shared_carrier` on (`ROOMLERD_OVERLAY_SHARED_CARRIER`,
config key `overlay_shared_carrier`), the daemon binds **ONE process-wide
socket set** (`crates/tunnel-core/src/overlay/carrier_plane.rs`) that every
org's engine attaches to:

- inbound is demultiplexed by the **WireGuard receiver index** (session
  indices are allocated plane-wide, unique across orgs), so two orgs'
  sessions arriving from the SAME remote `ip:port` — the post-migration
  normal when the peer is also multi-org — can never alias;
- handshake initiations (no index on the wire) route by per-engine
  static-key trial authentication, WireGuard's own model;
- ONE srflx gather / NAT probe / keepalive serves every org; each runtime
  still advertises on its OWN control WS after its OWN join (the server's
  join-clears-srflx ordering holds per org).

⚠️ **A plane socket's receive loop reads on past errors about an EARLIER
datagram** (#2220). Windows reports an ICMP port-unreachable for a datagram
the socket sent as `WSAECONNRESET` (10054) on the NEXT receive. Such datagrams
are ordinary: one to a peer whose daemon restarted onto another port, to a
stale endpoint, or a disco ping to a LAN candidate that is another host on
this LAN.

Before #2220 the loop ended on that error, and the socket stayed bound and
advertised with nothing reading it. Its direct paths sat on DERP until
something rebuilt the whole plane: 107 s in the field, via the srflx watchdog,
and never at all for a socket the keepalive doesn't ride. Defender Firewall's
default inbound rules drop that ICMP, which is why it took a host with the
firewall open to show it.

`crates/tunnel-core/src/overlay/udp_recv.rs` is the one classification,
shared with the per-device demux (`wg.rs`) and the MagicDNS resolver (#2213).
Only real OS sockets use it: a relay carrier reports a CLOSED session as
`ConnectionReset`, and reading on past that would spin.

It reads on past 10054, an oversized datagram's 10040 and, since #4963,
`WSAENETRESET` (10052): Windows' report of an ICMP time-exceeded, drawn by a
datagram caught in a routing loop on its way, as while a full-tunnel VPN
changes routes underneath. Each such report is one ICMP, consumed by the
receive that returns it, so reading on cannot spin. std reads 10052 as
`Uncategorized`, so the set names it by its raw code
(`recv_error_is_transient`, `crates/tunnel-core/src/overlay/udp_recv.rs:54`).

Default ON since rc.339 (after the 4-host field soak: winhost-a + fleet-host-2 +
fleet-host-1 + buildhost, both flags, 08-08→08-10). Explicit `overlay_shared_carrier =
false` is the kill switch: per-runtime binds, byte-identical to the
pre-plane behavior, retained until the compensation-stack deletion. On Linux such a host follows a changed LAN address only with its next control connection ([overlay-nat-traversal.md](overlay-nat-traversal.md), #5336).
Rebuilds under the flag are PLANE-WIDE (P1-d): any org's trigger
tears every org down (`Teardown`/ack, 3 s straggler timeout), the plane
re-binds ONCE, and every org re-establishes on `Ready`.

### Per-org TUN adapters (the only path since W7c)

The second half of multi-org v2: with `overlay_multi_org` on, each org gets its
**own adapter** (`per_org_systun_factory`, `agents/roomlerd/src/overlay.rs:335`).
It shipped behind `overlay_tun_per_org`, default ON since rc.339; W7c deleted
the switch along with the shared adapter it chose between, so neither the key
nor `ROOMLERD_OVERLAY_TUN_PER_ORG` is read any more:

- the primary KEEPS the legacy `IF_NAME` (`roomler` on Windows, `roomler0`
  on Linux) + GUID (no adapter churn on the mode flip); a secondary is
  `<IF_NAME>-<tenant-prefix>` with a stable per-org GUID (`org_tun_guid` —
  SHA-256, RFC 4122-shaped). The tenant prefix is clamped to fit Linux's
  15-char `IFNAMSIZ` (Windows `roomler-` → 7 hex; Linux `roomler0-` → 6),
  so the secondary adapter name never overflows and the org's TUN comes up;
- ONE address per adapter ⇒ OS source selection is trivially correct — the
  mux NAT, SkipAsSource reconcile, and Linux src hints never engage (their
  `roomler status` evidence counters stay zero, which is exactly the
  Phase-3 deletion gate);
- each adapter's derived-ULA on-link is NARROWED to its block
  (`/(96 + v4_plen)`, a `/22` org → `/118`; the primary's is narrowed too —
  its whole `/96` would cover every sibling's embedded range), so v6
  longest-prefix picks the right adapter;
- the boot stray-adapter sweep structurally EXEMPTS `roomler-*` (orgs come
  up at their own pace; a sibling's persisted adapter is not a stray). It runs
  once, at the first bring-up whose program starts: one that another program
  has open is tried at the next (`StraySweep`, `overlay/tun.rs`);
  explicit org removal owns real adapter deletion. The end of an org's loop
  (a change of its mode, a removal) drops the process's device handle, once
  the runtime that used it has ended; a reconnect keeps it, so an EDR-watched
  host never sees device churn there;
- remote desktop's ICE stays off every `roomler-*` adapter unless the device
  allows the overlay. The address filter does that, on every OS: the peer.rs
  interface deny-list is a no-op on Windows, where webrtc-util names every
  adapter `""` ([remote-control.md §4.4](remote-control.md#44-whether-a-session-may-ride-the-overlay-1882),
  with its one gap, #3359). The LAN gather's `roomler` prefix filter already
  covers them.

The kill switch it shipped with (`overlay_tun_per_org = false`, back to the
shared-TUN mux of §4.4 and §4b) went with the mux in W7c.
`overlay_shared_carrier` (§4a) still composes independently and is still on by
default.

### The sibling route defence — counters, the overlap WARN, the stress cells (FR-68)

Two adapters on one host means two route guards, and #1237 is what happens
when they fight: each per-org runtime evicted the other's
`fd72:6f6f:6d6c::/96` on every wave — ~100 carrier revalidations/min, **718
evictions/day on neo16** — for weeks, with nothing failing. #1246 closed it
(narrowed prefixes + a sibling exemption, above). FR-68 made it *measurable*,
and then catchable before the field. The per-row decision of one guard wave,
on Windows (`defend_self_route`, `crates/tunnel-core/src/overlay/tun.rs`):

```mermaid
flowchart TD
    W[route-guard wave<br/>ROUTE_WAVES += 1<br/>tick · event · pulled] --> R{a route for OUR<br/>derived-ULA prefix<br/>on a FOREIGN interface?}
    R -- no --> OK[nothing to do]
    R -- yes --> S{that interface is a<br/>SIBLING org adapter of ours?<br/>own_adapters registry}
    S -- yes --> SP[spare it<br/>ROUTE_SIBLING_SPARES += 1]
    S -- no --> EV[evict it<br/>ROUTE_EVICTIONS += 1]
    EV --> Y{same prefix keeps<br/>re-appearing?}
    Y -- yes, past the strike cap --> YL[yield the prefix<br/>ROUTE_YIELDS += 1<br/>issue 1328 — at ANY metric]
    NC[network change<br/>PathMonitor event] --> RV[forced rekey poke:<br/>every peer re-keyed, a healthy<br/>direct carrier can demote<br/>FORCED_REVALIDATIONS += 1]
    REG[adapter bring-up<br/>own_adapters::register] --> OV{its v4 block overlaps<br/>a registered sibling's?}
    OV -- nested, e.g. legacy /10 + carved /22 --> WARN[WARN: OVERLAPPING v4 blocks<br/>names both blocks + the sibling<br/>a detector, not a fix]
    OV -- disjoint carved blocks --> QUIET[silent — the shipped fleet shape]
```

**The counters** (`crates/tunnel-core/src/evidence.rs`, surfaced by
`roomler status` as the `route guard` line) exist because the eviction WARN is
throttled to 1/min/prefix, so counting log lines under-reports by up to 40×:

```
route guard evicted=0 spared=0 waves=1348 [tick=1294 pulled=8 event=54] revalidations=384
           (cumulative — DIFF two readings, never judge the absolute)
```

| Counter | Climbs when | Read it as |
|---|---|---|
| `evicted` | a foreign route for our prefix was deleted | a route war in progress if it climbs per wave; `0` is healthy |
| `spared` | the foreign route belonged to a sibling org adapter and was left alone | the exemption being consulted. ⚠️ On a healthy multi-org host it is **static, not climbing**: narrowing makes the per-org prefixes disjoint, so the exemption is never reached. It climbs only when narrowing is OFF (`OVERLAY_V6_DEFEND_NARROW=0`) — then exactly one spare per wave |
| `waves [tick · pulled · event]` | every guard pass, attributed to its arm (#1282) | the rate is tick-driven and the same in a storm and at rest; a war lives in evictions **per wave**, not in waves |
| `revalidations` | a network change forced a rekey poke — every peer re-keyed, a healthy direct carrier possibly demoted | the cost of route churn, whatever causes it; ~100/min was the #1237 signature, but it is not by itself a sibling war (a quiet neo16 on 2026-10-29 read `revalidations` flat at 384 across a 5½-minute window with `evicted=0` and `waves` +22 — the counter moves with network churn, not with waves) |
| `yielded` | a prefix hit the strike cap and the guard stopped re-asserting it | the brake (#1328); `evicted` goes flat while it holds |

⚠️ **Diff two readings ≥ 30 s apart, and check for a DECREASE first.** The
counters reset at process start, so a reading that went down means the daemon
restarted and the diff is void — computing it anyway yields a confident negative
rate (CORPLAP-1, 2026-09-03: `waves 112 → 56`). The healthy multi-org signature
is the **pair**: `Δevicted = 0` *and* `spared` static.

**The stress cells** (FR-61's matrix, `roomler-ai-deploy` `vmtest/`, lane
`win11`, because the defence is Windows-only and an Ubuntu cell would pass
vacuously). Each enrolls a throwaway Win11 guest into **two** orgs (the second
by a standard single-use token — an ephemeral enrollment is refused once a
config exists — with `roomlerd org overlay <label> tun` before the daemon's ONE
clean start) and reads the counters over a 120 s window:

| Cell | Knobs | Establishes | Measured 2026-09-04 (Δ over the window) | Measured 2026-12-26 on 0.4.260 |
|---|---|---|---|---|
| `multiorg` | defaults | the healthy pair — no eviction, no spare, two adapters with disjoint `/118`s and **no `/96` row** | `evicted +0 · spared +0 · waves +80` | `evicted +0 · spared +0 · waves +8` |
| `multiorg-narrow` | `OVERLAY_V6_DEFEND_NARROW=0` + the two brakes off (below) | the exemption is load-bearing: two `::/96` rows, one per adapter, both surviving — one spare per wave | `evicted +0 · spared +80 · waves +80` | `evicted +0 · spared +8 · waves +8` |
| `multiorg-war` | `…NARROW=0` + `OVERLAY_SIBLING_EXEMPT=0` + the two brakes off (below) | the negative control: the pre-#1246 war reproduces — the two adapters delete each other's `/96` every wave, so one row survives | `evicted +67 · spared +0 · waves +80` | `evicted +80 · spared +0 · waves +80` |

⚠️ **The two controls run with settings no shipped device has.** `multiorg` keeps
every default. Two brakes that came after the cells were written take away what the
controls count, so both controls switch them off (#2204):
`OVERLAY_ROUTE_EVICT_WINNERS_ONLY=0` (#1405, on since 0.4.122: the guard walks the
route table only when a foreign route wins the lookup, and a sibling's is not
foreign, so `spared` stays 0) and `OVERLAY_ROUTE_YIELD=0` (#1328, on since 0.4.65:
after four lost rounds the guard stands down for 60 s and longer, so the war
pauses). With both brakes on, as shipped, 0.4.260 reads `spared +0` in
`multiorg-narrow`, which fails, and `evicted +4` in `multiorg-war`, which passes.
A quiet guard waves once per adapter every 30 s since 0.4.120 (#1884), hence `+8`
where the first reading had `+80`.

The cell reads `roomler status --json`, never the text, whose `route guard` line is
printed only once a counter is above zero. First it waits until every org is on
`tun` with two adapters up and two `route guard armed` lines in the daemon's log.
Then it judges the difference of two readings: at least one wave per 30 s
heartbeat, plus the pair in the table.

🔑 The negative control is a **PASS when the eviction counter climbs**, never an
expected failure — a cell whose control does not reproduce the war is not
measuring anything. It is also what caught the first `multiorg` PASS being
vacuous (one adapter: `enroll` writes every secondary with `overlay_mode: Off`,
and the driver had not switched it on). Both controls are separate guests, not
in-guest restarts: a running service's environment cannot change, and restarting
an ephemeral daemon unenrolls it.

**The overlap WARN** (FR-64 C2, implemented by FR-68 C2(b)): `defended_ula_prefix`
derives each adapter's defended v6 prefix FROM its v4 block, so nested blocks —
a legacy `/10` primary beside a carved `/22` — give nested prefixes and the war
can silently re-open. `own_adapters::register` WARNs with both blocks and the
sibling's name. It is a detector, not a fix: the structural answer (refuse to
carve a block inside a live one) is FR-47's reconciler. The condition is
unreachable on today's fleet (every org is carved, and the registry hands out
disjoint blocks), so it is locked by tests rather than a field read: the
decision (`overlapping_sibling`) and the emitted line, captured through a
thread-scoped subscriber (`a_nested_legacy_and_carved_pair_emits_the_overlap_warn`).

Kill switches, env-only (not config-bridged): `OVERLAY_SIBLING_EXEMPT=0`
(sibling rows are evicted like any foreign row), `OVERLAY_V6_DEFEND_NARROW=0`
(each adapter asserts the whole `/96`). Both default ON.

---

## 4b. Cross-org egress source normalization — the mux NAT (rc.328) — deleted in W7c

> 🗄️ **History.** This NAT compensated for two orgs' addresses on ONE shared
> adapter. With one adapter per org there is one address per adapter, and the
> OS picks the source correctly by itself, so W7c deleted it with the mux
> (§4.4). Kept for the field record below.

With two org addresses on the ONE shared adapter (§2), the **OS** picks the
source address for locally-originated traffic — and with nested blocks (a
legacy `/10` beside a carved `/22`) it can pick the WRONG org's address.
Field 2026-08-09 (winhost-a): Windows deterministically sourced grox-bound
packets from the jovanov address; Linux fleet nodes did the equivalent
(`inet_select_addr` is address-order-dependent). The packet rides the correct
pair (demux is dst-based), but a **single-org receiver** RPF-flags the foreign
source (`rx_denied_noroute` in `peers --json`), replies to an address it
cannot route, and the reply blackholes into its own on-link block route —
100 % loss on everything the multi-org host initiates toward single-org
peers, while dual-org receivers work by reply-hairpin accident and IPv6 is
immune (one overlay v6 per host).

Two-layer fix:

- **Prevention (Linux):** every route the mux installs carries
  `src <org-self>` (RTA_PREFSRC), so the kernel can't mis-pick
  (`TunIo::add_peer_route_from` / `add_cidr_route_from`).
- **Normalization (all platforms, the load-bearer on Windows, which has no
  per-route source hint):** the mux rewrites a host-originated v4 packet
  whose source is ANOTHER org's own address to the destination org's address
  (checksums fixed incrementally), records the flow, and restores the
  destination on matching replies so the OS delivers them to the socket
  still anchored to the original address (`overlay/mux_nat.rs` +
  `tun_mux.rs` hooks). Kill switch: `overlay_mux_nat`
  (`ROOMLERD_OVERLAY_MUX_NAT`), default **on**.

Accepted limitations (all narrow): no port translation — sockets on BOTH org
addresses colliding on an identical (proto, local port, remote, remote port)
4-tuple are indistinguishable on the wire; inbound ICMP errors quoting a
normalized flow are not un-NATed (moot at the uniform 1280 MTU); a
FRAGMENTED reply to a normalized flow is delivered to the wire address and
misses the anchored socket (ingress never rewrites fragments — a
half-rewritten train fails reassembly). TCP/UDP flows that cannot be
recorded (flow table full) pass through UNrewritten with a throttled WARN —
that keeps the pre-fix behavior plus the receiver-side breadcrumb, instead
of a silently-broken rewritten flow.

## 5. P3 — remote-control concurrency (shipped, #320 + #323)

Security first (#320): `Hub::dispatch` gained **session-party checks**.
`Terminate` / `forward_ice` / `forward_offer` previously matched on session_id
with a wildcard identity — any authenticated user who learned a session id
could kill it or inject SDP/ICE. The cross-pod terminate is authz'd and no
longer a silent pod-local no-op that returned `{"terminated": true}`.

Then capacity (#323): `rc_max_sessions` (1–8, default 2;
`ROOMLERD_RC_MAX_SESSIONS`) plus the five latent single-session
assumptions that made >1 unsafe — clipboard's single watcher slot, display-match
restore firing on any session close, per-tx controller unregistration, the
viewer's one-handler-per-type registry, and ungated INPUT/FILES data channels.
Until P6 the server kept **one INPUT holder** per agent; a second session was
created view-effective.

## 6. P5 — shared-floor encoder (shipped rc.303, #325)

Same-profile DC viewers share ONE capture + encoder. Rates merge **pre-encode**
into a floor (keyframe union, MAX frame-skip divisor, min dials): tee-side
dropping of delta frames would break reference chains, because the 13-byte DC
header carries no sequence number. A joiner buffers until the next IDR; a
viewer that sustainedly needs far less than the shared rate spills to its own
encoder, bounded at 2 pipelines total. The viewer badge shows `· shared ×N`.
An owner whose capture has no picture tells every follower why, and every later
joiner as it joins (FR-80's `rc:media-unavailable`, #3260,
[`remote-control.md` §5.1a](remote-control.md#51a-when-capture-cannot-open-the-session-says-why-fr-80)).
An owner whose capture waits on its host tells them that too, a later joiner
with the time the wait has left, until its next frame (FR-93's
`rc:media-waiting`, #3423).

### 6.1 One dead viewer never starves the others (#5077, #5081)

The production gate paces the whole pipeline to its slowest link, so a viewer
that vanishes with no end (a killed browser, a dropped network) used to starve
every other viewer of the pipeline: its data-channel send parks in SCTP flow
control on the dead path, its queue fills, and the owner's gate stays shut
until that session ends, tens of seconds later. The healthy viewer's own stall
watchdog gave up after 10 s and re-dialed (field, 12-17: and when the dead
session ended in the re-dial's gap, `lock_on_end` locked the console). Each
side now lets go of the other within seconds:

| The dead viewer is | What notices | After | What happens |
|---|---|---|---|
| the owner's | each follower, while it waits (`FollowerGuard::detached`, `agents/roomlerd/src/media_share.rs:1611`) | the owner fanned out nothing for 4 s (`OWNER_QUIET_RELEASE`, `:471`), read every 500 ms; before its first fan-out, 7 s (`OWNER_STARTUP_RELEASE`, `:483`, #5081) | `release_a_quiet_owner` (`:1706`): the pipeline closes to joins and leaves the registry, and every follower re-dispatches (`PipelineClosed`). One of them owns the next pipeline and the others join it ([below](#one-pump-after-a-release-and-one-for-viewers-who-connect-together-5081)), and the owner goes on alone. |
| a follower's | the owner's gate (`Pipeline::followers_congested`, `agents/roomlerd/src/media_share.rs:827`) | that follower's queue was full at every read for 4 s (`FOLLOWER_STUCK_SPILL`, `:496`) | that follower is spilled to a pump of its own (`Spilled`), and the gate stops counting it. |
| both, together, with a third viewer healthy (#5081: two tabs of one killed browser) | each follower's watch, as for the owner's (`release_a_quiet_owner`, `agents/roomlerd/src/media_share.rs:1739-1772`) | the owner fanned out nothing for 4 s, the dead follower's queue is still full, and some follower has room | that read spills the dead follower (`Spilled`) and lets nobody else go. The release then waits 500 ms from the spill at every follower's watch (`spilled_at_ms`, `:1773-1777`), so the owner has that long to send again. An owner that still sends nothing lets the rest go, as for the owner's, about 5 s after its last send at the latest. |

- A healthy owner fans out every ~60 ms even on a still screen, because each DC
  pump re-sends its last frame as a keepalive (`IDLE_KEEPALIVE` in
  `agents/roomlerd/src/peer.rs`). Every `fan_out` stamps the pipeline
  (`agents/roomlerd/src/media_share.rs:958`).
- A joiner's quiet is counted from its join, so the wait for its first key
  frame is never read as a quiet owner.
- An owner that has not fanned out yet is starting, not quiet (#5081). Both DC
  pumps own their pipeline before they detect their transport (up to 3 s of
  polling), probe, and open their capture and encoder, and a slow path
  (TURN over 443 behind a corporate VPN) can hold the first frame past 4 s.
  Its followers let it go only at 7 s (`OWNER_STARTUP_RELEASE`,
  `agents/roomlerd/src/media_share.rs:483`): the detection's 3 s, then the
  quiet release's 4 s, as an owner that has sent gets. Not at rc.443's 10 s
  (`PIPELINE_STALE`): that is the follower's viewer's own stall limit
  (`RC_STALL_FAIL_TICKS`), so a release there would come as that viewer gives
  up and re-dials, the gap the 4 s release was set below. At 7 s the
  follower's own pump has 3 s to paint. The mark is `PipelineInner::fanned_out`
  (`:299`), set by every `fan_out` at `:960`, with or without a follower to
  fan out to, and read by the watch at `:1731`.
- An owner that told its followers why it has no picture (`rc:media-unavailable`,
  `rc:media-waiting`) keeps them while its own viewer may still see it: a pump
  of their own would open the same capture, and on a portal host ask its
  person a second time. Gated on the dead path of a viewer that is gone, such
  an owner never captures the frame that would clear its notice, so before
  #5081 it kept them until its session ended (the session watchdog's 20 s of
  `Disconnected`, or `Failed`). Both DC pumps hand the pipeline their own peer
  connection (`Pipeline::watch_owner_peer`, `agents/roomlerd/src/media_share.rs:593`,
  a `Weak`), and once it reads `Disconnected` (ICE's 5 s without an answer),
  `Failed` or `Closed`, the notice no longer holds them
  (`a_notice_keeps_the_followers`, `:1827`, read at `:1713-1719`). A watched
  peer that is gone, its `Weak` no longer upgrading, reads `Closed`. An owner
  whose peer is still arriving or connected keeps them, as before. The
  trade-off: an owner whose viewer drops out for 5 s or more while it waits
  lets its followers go, and they run a pipeline of their own: one more
  capture and encoder, and on a portal host without a restore token a second
  request to its person. #5077 took the same cost for an owner that sends
  nothing and told nothing.
- The owner's next frame ends what it told, and its followers count its quiet
  from that frame (`Pipeline::on_frame`, `agents/roomlerd/src/media_share.rs:1179`,
  #5081). With the notice gone nothing else keeps them, and the owner still
  opens its encoder for that frame, 2.9 s at the most measured. Counted from
  their join, the whole wait read as quiet: a person at the screen who said yes
  after 30 s would have been asked again, by the capture of a follower that had
  just left. A frame that ends no notice changes nothing: an owner that captures
  and sends nothing is let go.
- A quiet owner is never let go at a read that finds a follower full (#5081).
  Only `fan_out` fills a follower's queue, so a queue still full after 4 s in
  which the owner sent nothing took nothing in that time: that follower is
  stuck by the second row's own measure, and the watch spills it.
- After a spill, by a watch or by the owner's gate, no watch lets the owner go
  for 500 ms (`OWNER_WATCH_EVERY`). Each follower reads on its own 500 ms
  timer, so without that wait a second follower's read could land
  milliseconds after the first one's spill, before the owner had passed its
  gate again, and let everyone go. An owner that was gated on that follower
  alone passes its gate and sends again within a pass or two, well inside the
  wait, and keeps the rest.
- The watch spills only while some follower still has room. With every
  follower full (the owner's tab and its only follower's killed together, no
  third viewer) it spills and releases nobody, as before #5081: a spill would
  serve nobody, and before the wait below it started a pump for a viewer that
  is gone, a capture and an encoder, and on a portal host without a restore
  token a consent dialog that nobody answers. The cost: an owner whose own
  path stalls for 4 s or more while all its followers are dead is not freed of
  them by the watch. Once its path drains, its gate reads them again and waits
  up to 4 s more for its own spill (the second row).
- That follower is the watch's to spill, not the owner's gate's. The gate reads
  no follower on a pass that the owner's own full queue shuts (the send
  channel's term comes first in both DC pumps, `agents/roomlerd/src/peer.rs:4740`, `:8789`).
  On the `dc_sink` path the FFmpeg pump waits on its own sink before the gate
  (`agents/roomlerd/src/peer.rs:8623`), and a wedged owner reads nothing. Before
  #5081 a full follower held the release, so the owner's viewer and a
  follower's viewer gone together starved a third, healthy viewer until the
  owner's session ended. The R8 stage path reads its followers on every pass
  (`FanOutSink::serve`) and has the same watch.
- A session that leaves its pipeline, spilled or let go when the pipeline
  closed, re-dispatches (joins a pipeline, or runs a pump of its own) only
  while its own viewer may be served (#5081). Both DC session dispatchers
  await `FollowerGuard::detached_for` (`agents/roomlerd/src/media_share.rs:1638`;
  `agents/roomlerd/src/peer.rs:3920`, `:4038`), which after the detach reads
  the session's peer every 250 ms (`until_a_pump_may_start`,
  `agents/roomlerd/src/media_share.rs:1908`). So the spill no longer opens a
  capture and an encoder (and on a portal host without a restore token a
  consent dialog) for a viewer that is gone:
  - `Disconnected` or `Failed` holds the session (`a_pump_may_start`, `:1862`).
    A `Disconnected` peer may come back, and the session then re-dispatches;
    if not, the session watchdog ends the session 20 to 25 s later
    (`DISCONNECTED_GRACE`, read on a 5 s tick), and its teardown aborts the
    wait, as it does for a `Failed` one.
  - `Closed` never comes back: the wait ends there, `detached_for` answers
    `None`, and the dispatcher returns with no pump and no join (#5087).
  - A follower let go when its pipeline closed goes on at once while its peer
    is still arriving or `Connected`, as before. One whose quiet owner was
    let go reads its own viewer first (`until_its_viewer_answers`): the
    owner's browser may have held both. The owner sent nothing for 4 s, so a
    viewer that lives has acknowledged everything on `video-bytes`, and its
    follower goes on at once. A viewer killed with the owner's leaves its last
    frames unacknowledged, while ICE still reads it `Connected` for up to
    1.2 s. Then the follower reads its peer and those bytes every 250 ms, for
    2 s at the most (`SPILL_PEER_GRACE`): a peer that falls holds it as above,
    and fewer bytes than at the reading before are the viewer's answer. Not
    after an owner that ended or was evicted: it may have sent a moment ago,
    and a healthy viewer then still owes its last frame.
  - Not caught: a viewer that dies during the owner's 4 quiet seconds owes
    nothing, so its follower runs a pump until ICE reads it down.
  - A spilled follower whose peer still reads `Connected` reads it on for 2 s
    (`SPILL_PEER_GRACE`, `:1895`) before its pump. A spill comes 4 s at the
    earliest after the viewer's last packet, its queue full at every read for
    4 s. With moving content the chunker parks within a second of the
    viewer's end, once SCTP's 128 KiB pending queue fills
    (`crates/vendored/webrtc-sctp/src/queue/pending_queue.rs:26`), so the
    spill comes 4 to 5 s after it. ICE reads `Disconnected` 5 s after the last
    packet it received, on a check loop that ticks every 200 ms, connected
    too (`crates/vendored/webrtc-ice/src/agent/agent_internal.rs:354`,
    `:807-810`): 5 to 5.2 s after the viewer's end, up to 1.2 s after the
    spill. A peer that falls inside the grace holds the session as above. One
    that stays `Connected` through it is on a path slow but alive, and gets the
    pump of its own that a spill is for, 2 s later than before.
  - The peer connection's state is read, not the video channel's: a data
    channel reads `Open` on a dead path until SCTP gives up.
  - **Field-verify the spill with moving content on the host (a video
    playing).** On a still screen the frames are small, the chunker parks long
    after the viewer's end, and `Disconnected` comes well before the spill,
    so a still screen never meets the race the grace is for.
- A follower's chunker stops at its detach, between frames
  (`spawn_follower_chunker`, `agents/roomlerd/src/media_share.rs:2488`, the
  read at `:2511`): before #5081 it drained up to 12 queued frames of the
  pipeline it left onto the same channel as the session's next stream.
- rc.443's eviction: a joiner that finds the owner silent for 10 s evicts it,
  as before, unless the owner's open waits for the desktop's own dialog (#5345,
  [§6.2](#62-what-each-session-is-told-whoever-runs-the-pump-5337-5345)). Since #5081 the entry leaves the registry before the followers are
  told, as at the owner's own end. Told first, one of them could ask for the key
  three times while the closed pipeline still held it, and run a pump of its own
  beside the next owner's. A gated owner beats in its gate, so only the
  follower's own watch catches it.
- The registry's lock is never held while a pipeline's is taken (the order
  stands at `registry`, `agents/roomlerd/src/media_share.rs:519`): the spill gate
  takes them the other way round.

#### One pump after a release, and one for viewers who connect together (#5081)

Both DC session dispatchers enter a profile through `media_share::join_or_own`
(`agents/roomlerd/src/media_share.rs:2291`): the session joins the pipeline that is there, or owns a
new one before its pump opens anything. Who owns it is decided under the
registry's lock. A session that finds no pipeline and then loses the key to
another one asks to join again, three times at the most (`CLAIM_TRIES`, `:2279`).

Before, the pump registered the pipeline, and libvpx's 4:4:4 pump only once its
capture was open and its transport detected, up to 3 s after it started. Two
sessions that came inside that time each found nothing, and each ran a capture
and an encoder until its session ended: the followers of a released owner (field,
12-26: 3 of 3), and two viewers who connected together.

```mermaid
sequenceDiagram
    participant O as owner (its viewer is gone)
    participant A as follower A
    participant B as follower B
    Note over O: sends nothing for 4 s
    A->>O: the watch lets every follower go
    par
        A->>A: join: no pipeline. Claims the key, owns it
    and
        B->>A: join (or: loses the key, then joins)
    end
    Note over A: opens its capture and its encoder
    A->>B: the picture, from one pump
```

- **However the owner ends before its first frame**, who joined goes on at once:
  the pump holds the `Pipeline`, and its `Drop` (`:1238`) detaches them, on a
  return, on its session's end during an open, and on a panic. Off Linux a
  capture opens inline, so there a session that ends during an open lets them go
  when that open returns.
- **A capture that was refused is not such an end.** The owner stays, and who
  joined, before the refusal or after it, hears the reason at once (#3260). When
  that owner leaves, one of them opens the capture again and the others join it.
- **The key never changes under who joined it.** A session falls back to another
  codec before it enters. A 4:4:4 encoder that falls back to 4:2:0 keeps the key,
  which is the profile that was asked for.
- **A second libvpx viewer waits for the first one's connection.** The owner
  hands out nothing until its own video channel is open. With the first viewer on
  a slow relay and the second on the LAN, the second one's picture is black until
  that channel opens, or for 7 s and the start of a pump of its own. Before, it
  had its own pump from the start. The FFmpeg pump's second viewer always waited.
- **A viewer can meet two standstills in a row.** Where the follower that owns the
  next pipeline has a viewer that died in the seconds before the release, the
  healthy viewer gets about 1 s of picture and then waits for a second release,
  each standstill under 6 s.
- **A spilled follower asks for no join.** It runs beside the pipeline that evicted
  it.
- **Off:** `shared_encoder = false` (`ROOMLERD_SHARED_ENCODER=0`). Nobody joins, and
  every session runs a pump of its own.

### 6.2 What each session is told, whoever runs the pump (#5337, #5345)

A notice belongs to the session that sees the picture, not to the session whose
pump makes it. The pump's capture finds something out once, and the pipeline
tells every session on it, the owner and its followers alike. Each session has a
`SessionNotices` (`agents/roomlerd/src/session_notices.rs:50`) that its
dispatcher makes before it joins or owns a pipeline and holds for as long as its
media task runs. So a session that takes the pump over still knows what it was
told as a follower.

| | A session joins | It takes the pump over | It leaves |
|---|---|---|---|
| **why there is no picture, or what the capture waits for** (§6) | what stands, a wait with the time it has left | what its own open comes to | – |
| **the desktop's dialog is open**: its row in the device's list of live sessions reads `asking`, and the "Being viewed" banner stays away ([desktop-companion.md §12](desktop-companion.md#12-the-session-banner-and-the-red-frame-fr-27-p9)) | marked if the pipeline's kept notice is a dialog | the mark goes along, because the desktop's request outlives who asked, and ends when the new open returns, whatever it returns | the mark goes with the session |
| **how far its input reaches** (`rc:input-reach`, [remote-control.md §6.1](remote-control.md#61-the-wayland-problem)) | what holds at its first picture, asked for afresh, or together with the owner where that has not been told yet | only an answer that differs from the last one it was told | – |

Each session that sees the picture has its own notice on the screen.

- Both pumps tell the pipeline once, right after their first open
  (`Pipeline::opened`, `agents/roomlerd/src/media_share.rs:1116`). The RTP
  track pump shares nothing and tells its own session.
- An `asking` mark ends with the first captured frame, with a refusal, with any
  other wait, and for the owner as its open returns. On the encode stage the
  first frame sent ends it. Where a capture that ran is opened again and the
  desktop asks, every mark ends as that open returns (`OpenWaits`,
  `agents/roomlerd/src/media_share.rs:1226`): all of them saw the desktop
  before, and after a refusal no picture would come to end a mark.
- Before that mark, and 2 s into the dialog, a session's row reads `nothing_yet`
  where the desktop asks first: it was given nothing of this computer so far, and
  the banner stays away as with `asking`. `Pipeline::opened` ends it for every
  session on the pipeline, and a join ends it for its own session where the pump
  has a capture already. A join of a pump that still opens does not. It is noted
  ahead of the first picture and never taken back, also not where the capture is
  opened again (`agents/roomlerd/src/session_given.rs`,
  [desktop-companion.md §12](desktop-companion.md#12-the-session-banner-and-the-red-frame-fr-27-p9)).
- An input that reaches everything is not told, also not after an answer that
  said otherwise: the page shows whatever it hears here as a warning. An older
  answer that is still on its way then does not go out.
- ⚠️ **The pipeline keeps that the owner was told how far its input reaches, not
  what.** A permission granted or lost since makes the answer untrue, and the
  page keeps a warning until it is closed. So the device is asked again for each
  session that joins, once a join and off the lock (`ask_for`,
  `agents/roomlerd/src/media_share.rs:1512`), and not before its first picture. The
  input route can come and go with the capture (a portal's RemoteDesktop session,
  the automatic `uinput`): asked while the capture is opened again, the device
  would say that nothing is reached. On a capture stage the pump goes on
  meanwhile and sends its last picture again, which is nobody's first one: the
  stage says while it opens its capture again (`Reopening`), each pump that puts
  its capture on one tells its pipeline so (`Pipeline::on_a_stage`), and who is
  due is asked for at the next picture after it. Where the pump has said that
  there is no picture, it is asked at once.
- ⚠️ **A page that is loaded again shares the picture of its own old session**
  until that one ends, 25 to 30 s after the reload: ICE reads the old viewer gone
  after 5 s, and the watchdog ends the session. Then it takes the pump over, and
  its own open finds out what holds. A follower that may be the owner again
  (`may_be_its_owner_again`,
  `agents/roomlerd/src/media_share.rs:377`: one name, and not known
  to be two users) is left to that open. It is not told before it how far its
  input reaches, because a warning that is untrue by then would stay on the page.
  And 10 s or more into a dialog it takes the wait over at once: an answer in the
  next seconds would go to the old session, and the person would be asked again.
  A second window or device of the same person reads the same, so that late in a
  dialog it takes the wait over too, as it always did, and the first window's open
  ends with nothing. If the owner's viewer is still there after 10 s
  (`MAY_COME_BACK_FOR`), these are two windows, and the second is told as anyone
  else, while a picture goes out.
- ⚠️ **The mark is set under the pipeline's lock, everything else is told after
  it.** The first frame takes the same lock to end the marks. So a session that
  joins in that moment is either marked and unmarked, or never marked, and never
  marked after the picture. Nothing under the lock waits, sends or asks the
  desktop:

```mermaid
sequenceDiagram
    participant J as a session that joins
    participant L as the pipeline, under its lock
    participant O as the owner's pump
    alt the join is first
        J->>L: read the notice (a dialog): mark, and be a follower
        O->>L: first frame: the notice ends, and every mark with it
    else the picture is first
        O->>L: first frame: the notice ends, and every mark with it
        J->>L: no notice stands: no mark
    end
    Note over J: after the lock: rc:media-waiting, its notice on the screen
    Note over J: at its first picture: rc:input-reach, asked for afresh
```

**An owner that waits for a person is not a corpse.** Its open holds its pump,
which does not beat meanwhile, and rc.443 would have a joiner evict it after
10 s and open a capture of its own. That takes the desktop's one request over
([linux-capture.md §4.6](linux-capture.md#46-one-request-per-host-and-an-open-that-holds-no-worker-fr-93-p2d)),
so the first viewer's open ends with nothing. While the kept notice is a dialog
with time left, the joiner joins instead (`waits_for_the_person`,
`agents/roomlerd/src/media_share.rs:338`):

| | What bounds it |
|---|---|
| nobody answers | the request's own deadline, 120 s from when the desktop was asked. Who is told later is told what is left, so no joiner and no take-over puts it off |
| the owner's session ends, or its pump panics | the pipeline goes with the pump's task: the next viewer owns one at once |
| the owner's viewer is gone, its session not yet | its peer reads `Disconnected`, `Failed` or `Closed`, as in §6.1, and the eviction is due as before |
| the joiner may be the owner's own page, loaded again, or is a second window of the same person | nothing: it takes the wait over, as before |
| the person answers | the return of the open counts as a beat, and nobody who comes after it is told to wait. A pump that is silent for 10 s from then on is evicted as before, also one that has shown no picture yet. Allowed, everyone sees the one capture. Refused, everyone is told so, and nobody is let go into an open that would ask again, until a viewer who comes later than 10 s: a pump with no capture does not beat, so that one evicts it and opens its own |

## 7. P6 — InputArbiter (shipped rc.305/306, #329 + #334)

One process-global injection worker with per-session held state.

- **`free`** (default): all sessions inject; modifiers are **fenced** per
  session — the other sessions' held modifiers (HID `0xe0..=0xe7`) are
  neutralised around each burst, so one user holding Shift can't capitalise
  another user's typing. Cursor tug-of-war is accepted (TeamViewer does the
  same).
- **`exclusive`**: a single INPUT holder with request/grant over
  `rc:control.state`, and a 2 s idle takeover.
- Release-all on teardown, per-event actor audit, and `cursor:peer` ghost
  cursors so each session sees where the others are pointing. A held button is
  released **where the pointer is** (`InputMsg::MouseRelease`, #1945), never
  by a positioned button-up: that one moves first, and at the (0,0) it used to
  carry it opened GNOME's Activities hot corner.

`AgentCaps.input` gates the server's P3 single-INPUT-holder strip: the strip is
lifted only for arbiter-capable agents, so a mixed-version fleet can never end
up in chord chaos.

Two field bugs found and fixed in #334: the arbiter and the shared pipeline
broadcast their state during peer setup, **before** any control channel
existed (followers saw neither the participants chip nor the badge, and could
not request the floor in exclusive mode) — both now fire on control-DC open;
and deregistration moved to `Drop for AgentPeer`, the one point every teardown
path funnels through, which also fixed a display mode that could be left
un-restored.

## 8. P4 — cross-org realtime notifications (shipped, #324)

- **`device:presence`** WS events (online / stale / offline) carrying
  `tenant_id`. Emitted at hub register, at tx-gated unregister, and by a
  **cluster-singleton staleness sweeper** — stale and crash transitions have no
  socket-teardown moment to hook, so without the sweep a killed agent's badge
  would freeze forever. Exactly-once cross-pod emission comes from a Mongo CAS
  on a broadcast ledger; fan-out is coalesced per tenant.
- `tenant_id` added to `notification:new` and `message:create` too — without
  it client-side per-org routing is impossible.
- Consent requests now create an in-app notification row (the enum variant
  existed and was never used), and `notification:unread_count` is emitted on
  read mutations (the client handler existed with no server emitter).
- `GET /api/user/unread-summary` — per-org mentions / unread rooms / device
  alerts, refetched on `ws:reconnected` (replay-free recovery, matching the
  established doctrine).
- The UI routes non-active-org events into a per-org badge store instead of
  dropping them, and the org switcher shows per-org badges.

**Same-tab caveat:** switching orgs redials the shared WS and kills that tab's
RC session. Cross-org remote control means separate tabs.

---

## 8b. Consent names the asking org (#356)

A device in N orgs runs N signalling loops into one host, so "**Alice** is
requesting to control this device" is only half the decision: the same person
can be a colleague in one org and an outside contractor in another.

`ServerMsg::Request` carries `tenant_name`, resolved in
`resolve_session_authz` from the agent row it already loads (one extra tenant
read, only on a real session request) and threaded through `SessionAuthz` →
`DispatchCtx` → `create_session` — the path `consent_mode` and `input_mode`
already take. The cross-pod `rc.cmd` relay forwards it too, so a
foreign-homed device isn't left with an unlabelled prompt.

The agent falls back to its own org **label** when the server sends nothing
(older server), and to nothing at all on the primary enrollment — so a
single-org device looks exactly as it always did. `localapi::ConsentRequest`
carries `org`, and the tray modal renders an "On behalf of …" row, hidden
when the field is empty (an empty value is omitted from the JSON entirely, so
no blank row can render).

**One rule for every kind of prompt** (#2815). Exec kept its own copy, which
named the loop's label even on the primary enrollment, so its prompt read "On
behalf of **primary**" (field, 2026-10-24). `signaling::prompt_org` is now the
rule for screen control and exec alike, and `rc:rpc.exec` carries `tenant_name`
too ([fleet-rpc.md](fleet-rpc.md)). An SSH prompt shows no org line yet:
`rc:ssh.grant` names no org.

---

## 9. Failure modes

| Failure | Behaviour | Where |
|---|---|---|
| One org's server is down / its token is revoked | Only that supervisor backs off and retries; other orgs are untouched, each with its own `DOWN_SINCE` | P1 |
| An administrator changes the network mode of one org | That org's loop is replaced once the old one has ended (§3, "One owner of the loops"); its own sessions and tunnels are cut for about a second, the other orgs' go on | #5343 |
| An org removes the device and adds it again while the daemon runs | Its loop ended with the removal, and the join starts it again. Where that join is what turns `overlay_multi_org` on, no loop starts, neither control connection nor mesh, until the daemon restarts; the web app's notice names the restart. Before, it stayed offline there until the daemon restarted | #5343 |
| Pod roll | Every org's WS reconnects independently and re-lands on the current LB hash; rc/tunnel/media/derp rehome per the S6 cluster layer | P1 + S6 |
| Half-open WS (middlebox ACKs pings after the upstream leg dies) | Per-connection receive-liveness deadline (rc.293): no inbound frames for 80–90 s ⇒ reconnect | pre-existing, per-org since P1 |
| A netstack org's loopback SOCKS port is still held when its front starts | The front waits it out with a bind retry that doubles from 1 s to 30 s. It WARNs on the first failure and every 10th, and the stack logs `socks_front="not bound yet"` until the bind succeeds (`agents/roomlerd/src/overlay.rs:968-1027`). Before the fix it tried ONCE, and the org had no front until the next daemon restart while its log said the stack was up. The holder, measured on Windows: across a self-update, the post-install watcher held an inherited copy of the old front's socket, now impossible (`docs/remote-control.md`, the watcher) | #2836 |
| Redis down | Presence sweeper aborts rather than mass-emitting from a partial view; per-pod fan-out degrades to pod-local; the UI's slow poll is the belt | P4 |
| Agent crash mid-renumber | Node rows are written before the network row, so the worst case is nodes already on new addresses with the network still describing the old range — re-running the renumber is idempotent from there | P2b |
| Renumber loses the block-allocation race | The old block is already quarantined and the network keeps its old CIDR — safe, and the retry allocates above | P2b |
| Another tenant's carve wins the slot a GROW was about to claim | The write collides on `slot`; the re-read is scoped to the grow's position, finds nothing, and the retry lands above the winner — the joiner gets an address. Before: the re-read returned block 0, the grow was a silent no-op and the joiner was refused `AddressSpaceExhausted` | FR-68 AC3 |
| Two joiners trip the same grow at once | The loser's insert collides on the `(network_id, seq)` assigned-unique guard and it is handed the winner's row — one block per position | FR-68 |
| Renumber requested against a grown network | Refused 400 before any read or write, dry run included; the message names the blocks. A multi-block renumber is FR-47's reconciler | FR-68 AC4 |
| Two of our adapters serve nested blocks (legacy `/10` + carved `/22`) | `own_adapters::register` WARNs with both blocks and the sibling's name; the prefixes stay nested (a detector, not a fix) — renumber one org | FR-68 C2(b) |
| A device misses a renumber (offline) | It rejoins with a stale `self_ip`; peers already hold its new `/32`, so it is unreachable until it reconnects. Its old range is quarantined, so nothing else can claim it | P2b |
| An agent below the version floor is force-migrated | Its boot reconciler purges its own on-link route ⇒ that host's mesh blackholes until it updates | P2b |
| Two viewers, one host, mixed versions | An agent without `AgentCaps.input` keeps the P3 single-INPUT strip; only arbiter-capable agents go free-for-all | P6 |
| Encoder spill oscillation | Hysteresis on the deviation gate, hard cap of 2 pipelines | P5 |
| OS picks the wrong org's source address on the shared adapter | Mux NAT normalizes egress + restores replies (§4b); receivers count the foreign source as `rx_denied_noroute` | §4b |

## 10. Scale notes

- **Presence storms.** A pod roll reconnects a whole fleet within seconds.
  Fan-out is coalesced per tenant (`rc.presence_batch_ms`, default 2 s) and
  recipients are resolved once per tenant from a cached role→member set, so a
  200-device fleet produces one WS event per tenant, not 200.
- **Block space.** `/22` blocks give 4032 tenants × 1022 devices. A tenant that
  outgrows its block renumbers into a wider one (`prefix: 20` → 4094, `16` →
  65 534); the old block is quarantined, so growth costs address space rather
  than risking a collision. Under `multi_block_enabled` (dark, §4.2) it instead
  **grows** in place — a block appended, nothing renumbered — after which the
  renumber route refuses it (FR-68 AC4).
- **Sessions per host.** `rc_max_sessions` defaults to 2. P5 makes additional
  same-profile viewers nearly free (one capture + one encoder); different
  profiles still cost a pipeline each, bounded at 2.

## 11. Test map

| Area | Tests |
|---|---|
| Config v2 + enrollment dispatch | `agents/roomlerd/src/config.rs`, `enrollment.rs` units; the two-tenant integration test driving ONE agent lib into TWO TestApps |
| One loop an org (#5343) | `agents/roomlerd/src/org_loops.rs` units (a change, changes in a row, a refusal, a loop that does not end, the daemon's stop, `org rm` and a join) and `org_join.rs` (a push onto a loop of the daemon's start); `overlay.rs` (`end_org` waits for the runtime and frees the SOCKS port); `agents/roomlerd/tests/two_orgs.rs`, the daemon as a process against a scripted server that counts its connections |
| Block grid + allocator | `crates/remote_control/src/models.rs` units (grid rendering, prefix→width, buddy-alignment property, in-block leases) |
| Renumber planner + version floor | `crates/modules/network/src/routes/overlay_block.rs` units (preservation, compaction ordering, determinism, capacity refusal, numeric rc compare, fail-closed unknowns) |
| Renumber end-to-end | `crates/tests/src/overlay_tests.rs` — inert dry run, apply + invertibility + next lease, double renumber ⇒ quarantine trail, cross-tenant disjointness over mixed widths, floor refusal + force, permission gate, carve-new-networks-only |
| IPAM ceiling (P2a) | `allocate_host_stops_at_the_block_ceiling` |
| Growth + the allocator's races (FR-47 P5c · FR-68) | `crates/tests/src/overlay_tests.rs` — the one-way door (`turning_multi_block_off_after_a_grow_fails_the_boot_loudly`), a cross-tenant carve racing a grow (`a_cross_tenant_carve_racing_a_grow_is_retried_above_the_winner`), twin grows at one position, renumber refused on a grown network, the door flip installing the position guard; `overlay_growth_tests.rs` — a real join past the ceiling, and `agent-v0.4.42`'s decoder (verbatim) against the netmap it produces |
| Sibling route defence (FR-68) | `crates/tunnel-core/src/overlay/tun.rs` `own_adapters::tests` — the overlap decision's vectors and the captured WARN line; the counters are read in the field (`roomler status`), and the `multiorg` / `multiorg-narrow` / `multiorg-war` vmtest cells |
| Presence | sweeper claim/dedupe + payload `tenant_id` contract locks |
| InputArbiter | pure state-machine units incl. `close_leaves_no_residue_for_the_next_session` |
| Shared encoder | floor-merge, joiner-on-IDR, spill hysteresis |

## 12. Open items

- **The shared-TUN refusal path — RETIRED with the mux.** `TunMux`'s
  kernel half (a REFUSED registration leaving no address behind, a disjoint
  block really getting one, a released org really losing it) ran on every
  CI push as `tun_kernel_tests`, and caught `deregister` handing back the
  block BASE on its first run. #516 removed the shared-TUN mux and that
  module with it; each organization now gets its own adapter. The CI step
  that ran it ran no test from then until `tun_kernel_tests` came back with
  one about the overlay TUN's descriptor
  (`agents/roomlerd/src/overlay.rs:1551`, root +
  `ROOMLER_TUN_KERNEL_TEST=1`, a named skip everywhere else). The step,
  "Overlay TUN against real kernel networking", now fails unless the test
  ran.
- **macOS meshes, including multi-org — CLOSED.** `add_peer_route`,
  `add_cidr_route`, `del_*`, `purge_one` and the derived-v6 assign were
  `#[cfg(not(any(linux, windows)))]` no-ops and `add_address_sync` refused
  outright, so macOS had no per-peer `/32`s, no subnet routes and no second
  address — the overlay leaned entirely on the device's connected route.
  The mechanical cause was the interface name: `IF_NAME` was defined only
  for Windows and Linux, and utun numbers are kernel-assigned anyway
  (`utun3`, `utun7`, …), so any `ifconfig`/`route` call there would have
  addressed an interface that does not exist. `SystemTun` now captures what
  the OS actually named the device and every macOS arm uses it, with BSD
  forms throughout (`ifconfig <utun> inet A A netmask M alias` for the
  point-to-point interface; delete-then-add for routes, since BSD `route
  add` has no idempotent form).
  `enumerate_if_routes` stays empty on macOS, for the right reason: the
  boot reconciler exists for a PERSISTED device, and a utun dies with the
  fd that created it, taking its routes along — there are no orphans to
  clean.
  This stayed undone because writing OS networking you cannot run is worse
  than a loud refusal. It is run now: a `macos-latest` CI step creates a
  real utun and asserts against `ifconfig` / `netstat -rn` that a second
  address lands, a peer `/32` lands, a subnet route lands, and each comes
  back off — plus that the utun name really is kernel-assigned, so the
  hardcoded name cannot quietly return. Two orgs on one Mac were run on the
  released 0.4.143 (FR-97 P1d, macOS 15): the primary's runtime came up on
  one utun and the secondary's on the next, the anchor of the secondary's
  org routed through the secondary's utun and answered 5 of 5 pings, its
  MagicDNS bound to that utun, and a clean stop took both utuns and their
  routes away. (If a persistent macOS mesh member
  is ever wanted, a rented Apple-silicon Mac mini is ~€0.11–0.22/h with a
  24 h minimum lease — Apple licensing, which AWS EC2 Mac carries too.)
- **Netstack is per-org.** ~~One handle channel, one SOCKS port, one ping
  backend, none org-scoped~~ — each org now has its own stack and its own
  front, so two orgs in netstack mode both get a mesh. What genuinely
  cannot be shared is the PORT (one TCP listener): it keeps an owner, and a
  second org configured onto the same one withholds with an actionable
  message. The primary reads `ROOMLERD_OVERLAY_NETSTACK_SOCKS`; a
  secondary sets `netstack_socks_port` on its `[[orgs]]` entry and
  deliberately does not inherit the env key.
  ⚠️ **Until #2493 the secondary half of this was dead code.**
  `AgentConfig::for_org` switched every non-`tun` secondary's overlay off, so
  a netstack secondary joined nothing while every surface said `overlay
  netstack`. FR-49 had made netstack the default for `enroll --overlay`, which
  made this the common case, and #2493 measured it on 0.4.143: no listener on
  the port, no peers, no log line. Now `for_org` turns a netstack secondary on
  when it has its own port and key (`crates/agent-core/src/config.rs:2246-2248`),
  and `derived_netstack` sends it to its stack rather than to the per-org TUN
  that the device-wide `overlay_multi_org` would pick
  (`agents/roomlerd/src/overlay.rs:328`). A port that is unset is **picked**:
  - at `enroll --overlay`, `org overlay <org> netstack` and a pushed join;
  - at daemon start, for an entry from before the fix.

  The pick is the first free loopback port in 10800–10899, below every OS's
  ephemeral range, that no other enrollment claims
  (`agents/roomlerd/src/org_join.rs`, `pick_netstack_port`). Free means
  nothing answers there and it binds: Windows and macOS let a loopback bind
  shadow another program's listener on the wildcard address, which only the
  connect sees. The CLI prints where the front is.
- **Block reclaim** — `POST /api/admin/overlay-block/reclaim`, platform
  operator, dry-run by default. Quarantine stays permanent by default for
  the original reason (a device that missed a renumber may still believe it
  holds an address in the old range), and reclaiming requires both a
  minimum quarantine age and no live node anywhere inside the range. The
  shape that makes this safe: **a reclaimed range is the allocator's
  exhaustion fallback, not its default** — normal allocation stays strictly
  monotonic-upward, so the risk is paid only when the alternative is no
  address at all. `GET …/overlay-block` reports
  `headroom { total, used, burned, reclaimed }`.

## 13. Archiving an organization

`Tenant.is_archived` existed from the first migration and nothing read it,
so "retire an org" had no meaning and there is no tenant-delete route at
all. It means this now: **an archived organization stops acting and keeps
everything it knows.**

`POST /api/tenant/{id}/archive` — **owner only**. Five effects:

1. hidden from the org switcher (`GET /api/tenant`; `?include_archived=true`
   still lists it — this is not erasure);
2. no new device enrollments — a daemon or a `roomler` tunnel client, into a
   new row or back into its old one — and no token minted for one (#3042): the
   three mint routes refuse with the enroll routes' own sentence, so the person
   hears it where they asked rather than in someone's terminal later;
3. no new remote-control sessions;
4. its devices leave its mesh — every enrollment revoked, tunnel clients
   included (#3042), every overlay node released back to the address pool, its
   block quarantined. A join into an archived org is refused whatever its row
   says, so nothing racing the teardown takes an address on the way out;
5. everything else — rooms, messages, files, members, roles, audit —
   retained untouched.

`POST /api/tenant/{id}/unarchive` restores 1–3. It deliberately does NOT
resurrect the revoked enrollments or the quarantined block: a device that
never saw the archive may still believe it holds an address in that range,
and re-issuing it is how two tenants end up sharing addresses. Devices
re-enroll; the org carves a fresh block.

Owner-only because effect 4 revokes every device's enrollment — not a
MANAGE_TENANT delegate's surprise. Archiving twice is a 400 rather than a
silent no-op that would report `devices_revoked: 0` and read like success.

Not a delete, and the reason matters: an org's data is entangled with
people who belong to other orgs, and erasure has no undo. If true erasure
is ever needed it belongs in a separate, explicitly destructive job layered
on top of this one — archive first, purge later.
