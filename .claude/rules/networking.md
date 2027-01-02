---
paths:
  - "agents/roomlerd/src/**"
  - "agents/roomler-cli/**"
  - "agents/roomler-cli-shim/**"
  - "agents/roomler-desktop/src/**"
  - "crates/tunnel-core/**"
  - "crates/derp-relay/**"
  - "crates/tcp-turn-conn/**"
  - "crates/localapi/**"
  - "crates/agent-core/**"
  - "crates/no-wait/**"
  - "crates/os-lookup/**"
  - "crates/modules/network/**"
  - "crates/modules/fleet/**"
  - "crates/remote_control/src/models.rs"
---

# Networking — pillar 2 invariants

<!-- Moved from CLAUDE.md on 2026-10-28 (verbatim then; re-worded on 2026-12-12 into one rule a bullet, no rule changed), when that file had grown to 58 KB and was
     loaded on every prompt and into every subagent. CLAUDE.md keeps a one-line pointer per topic plus the cross-pillar invariants. This file loads only when Claude reads
     or edits a file matching `paths:` (Claude Code path-scoped rules). Keep it under 40,000
     characters: from Claude Code 2.1.309 an on-demand file is cut there. Block HTML comments like
     this one are stripped before the model sees the file. -->

Read this before designing or changing anything in the overlay, tunnels, DERP, relays, roomler SSH, fleet RPC, multi-org or remote configuration. Mechanics and history: `docs/overlay-communication.md` and the docs it links.

### Pillar 2 design goal — read before touching networking code

> **A resilient, secure private network that "just works" — at maximum performance and lowest achievable latency — across varied and complex real-world network infrastructures.**

Six commitments, all load-bearing in the code today; don't regress them. Mechanics: `docs/overlay-nat-traversal.md`, `docs/overlay-communication.md`.

1. **Best carrier that works, always measured, never assumed.** LAN → direct-public → srflx hole-punch → single-relay (TURN) → org relay (FR-19) → DERP over WSS :443, chosen by a server verdict over measured `CapVector`s.
   - Heuristics may detect; they never decide.
   - **Never ratchet**: a node that fell to relay keeps re-attempting direct (make-before-break, then relentless re-upgrade).
2. **A floor that always connects.** With every UDP path blocked, DERP over TLS :443 still carries the mesh (`derp_floor`). Connectivity is never all-or-nothing.
3. **Never self-wedge.** A mesh feature must never cost the operator their own remote access to the box. Route/exit/firewall changes pin carrier + control-plane exemptions FIRST, and withhold the change if they can't. Route guards re-assert; boot reconcilers heal stale state after a hard exit.
4. **No OS privileges required as a fallback.** Where a TUN or routing table is unavailable or owned by someone else, `overlay-netstack` gives the same mesh through a userspace stack + loopback SOCKS5 front, with zero routing changes.
5. **Default-deny, tenant-scoped, end-to-end encrypted**: overlay ACLs, tunnel ACLs, and an agent-local gate that survives a compromised server. Every decision audited.
6. **Field-validated, not CI-validated.** Proven on the real fleet across the topologies of the acceptance bar (`CLAUDE.md` §2) via `roomler exec` after every roll. CI green ≠ done.

### Networking

Start at `docs/overlay-communication.md`. Sub-topics: `overlay-nat-traversal.md`, `overlay-exit-nodes.md`, `overlay-wfp.md`, `multi-org.md`, `magicdns.md`, `tunnels.md`, `tunnel-install.md`, `roomler-ssh.md`, `fleet-rpc.md`, `remote-config.md`, `ephemeral-nodes.md`, `device-naming.md`, `peer-relays.md`.

#### Overlay address leases (`docs/overlay-communication.md` §1)

- **The release order is load-bearing:** CAS-tombstone → pool the host → hand the node in as gone (`teller::gone`), which tells the devices.
  - Winning the CAS is the release token, so two concurrent removals can't pool one host twice. This order only ever leaks a host.
- ⚠️ **A join that cannot read its owner's row after its write keeps the node only if it was this device's before** (`had_it`, #5580). "Always keep" leaves a removed device a live node: its removal may have looked for one before the join wrote it.
- ⚠️ **Pooling before the tombstone** would hand the address out while the old row still held it, and the unique index would lock that joiner out permanently.
- ⚠️ Rows are tombstoned, not deleted, and lookups are live-scoped ⇒ **removal is final**: a re-enrolled machine gets a fresh lease, never the revived tombstone.
  - Its agent row comes back as a new device (#3627). Before the row is live, `agent_revived` releases a lease the removal left, through `release_overlay_node` (the same order), and takes the device out of the tunnel policies. Evict = "force a new lease", not a ban.
- ⚠️ Client-side teardown is keyed by pubkey, never by IP.
- **Every message about other devices is made in `crates/modules/network/src/teller/pass.rs`**, from one reading of the network (#5564). A handler writes its change first, then hands in *who* changed (`teller::said`, `changed`, `gone`, `everything`), never a row. A netmap or a delta made anywhere else has no place in the order of the others; a test refuses it.
- **A join that brought no netmap is sent again by the overlay runtime, never by the signalling loop** (#5582, `runtime/join_again.rs`, `docs/multi-org.md` §4.2): the connection is well, so nobody dials anew.
  - ⚠️ Every join goes out through `send_join` or `run_rejoin_plan`. One sent past them is not counted, and where the server says nothing the device stays out.
  - ⚠️ Silence counts as well as a refusal: a server up to 0.4.273 whose database is away says nothing.

#### The route guard's pass (`docs/overlay-communication.md` §8, "On Windows nothing waits for a wave")

- ⚠️ **A write in one of its steps asks `route_pass::may_write()` first** (#3471): a pass can come back long after its overlay ended. On Windows the calls of `overlay/route_calls.rs` ask by themselves.
- ⚠️ **Never ask Windows for its adapters (`if_addrs`) on a thread of a runtime**: on a full processor the answer took up to 36 s, and one thread that waits can stop every timer and socket of the daemon. Ask `overlay::adapters::HERE`: `settled()` where you can wait, `at_hand()` where you cannot. A loop makes the answer an arm of its `select!` (`runtime/own_addresses.rs`), it does not await it in one.

#### The OS TUN (`docs/overlay-communication.md`, "A TUN that is taken away")

- ⚠️ **Only the read says that the TUN is gone** (#5253): the runtime ends on it, and the control connection's keepalive starts a new one. Three things carry that, and without any one of them the mesh stays down until a restart, with its peers still listed.
  - A `TunIo` ends its read when its device is gone.
  - A device around another one (`SplitTun`) hands that end on.
  - `SystemTun::is_alive` says no for such a device, or the process-lifetime cache gives it to the next runtime.
- ⚠️ **The kernel puts the IPv6 address back after a down, not the daemon** (#5318): the bring-up sets `keep_addr_on_down` for our own interface.
  - Never for `all` or `default`, and not on a TUN another program made: that one outlives the daemon, with the value and the address.
- ⚠️ **An IPv6 address that went with IPv6 is written again; one that somebody took away is not** (#5371, `overlay/link_v6.rs`). The kernel's stamp of the link's IPv6 tells the two apart, never the address alone, and the stamp counts only where no other address of the link stands from before: other things move it too. Without that, IPv6 off and on faster than a look reads as a removal, or a removal by hand is fought.
- A refused WRITE is one lost packet, never the device's end: a Linux TUN refuses every one while its link is down.

#### A changed LAN address on Linux (`docs/overlay-nat-traversal.md`, #5336)

- ⚠️ **The lines of `ip -o monitor route addr link` hold no class, and `label` must not be asked for**: it would open the arm of the forced pokes (`lifecycle::netchange_action`) for every container that comes or goes.
  - The snapshots say which address changed (`overlay/lan_follow.rs`), and the sockets are bound anew only when no address *worth* a socket is left that has one. A rebuild re-joins and re-gathers for every organisation and cuts the carriers on every socket it closes, so a wider rule is a storm on container hosts, cluster nodes and VPN clients.
  - ⚠️ The filter cuts both ways: an address that wrongly counts as worth a socket is "one left", and keeps a host off its LAN. A new kind needs its cell in both directions.

#### A rebuild of the shared direct sockets (`docs/overlay-communication.md`, #5346)

- **A rebuild for a changed ADDRESS (`rebuild_on`) keeps the sockets that a bind would open again just as they are, and every other one (`request_rebuild`: a resume, the watchdog) keeps none.** A new cause takes `request_rebuild` unless an address is all that can have changed.
  - ⚠️ What stays is named once, in `Teardown { stay }`. A runtime that ends other carriers than those leaves one on a closed socket, or keeps a port from the next bind.
  - ⚠️ Whatever else holds a socket's `Arc` over a rebuild (the last gather's punch socket did) sends that address to the next port of the band.

#### Overlay exit nodes (`docs/overlay-exit-nodes.md`, default-OFF)

- **An admin approval writes `is_exit_node` and adds `/0` to `approved_routes`.** The route list is the data-plane signal, not the flag alone.
- **Core invariant = never self-wedge**: pin `/32`/`/128` carrier + control exemptions first, then install the split-default, else WITHHOLD.
  - ⚠️ The task that reads the adapter and its pump start before the first `reconcile_exit_routing` (#5255). That call puts the default route into the adapter and then makes a DNS change, for minutes on a busy PC.
- ⚠️ **What must be undone on a stop starts with the stop, never in a `Drop` the runtime runs** (#5050): the runtime is let go within 3 s and the service host ends the worker at 8 s, so a Windows router's revert behind the DNS reverts never came. The stop's PowerShell outlives a worker that is ended, so it clears the ledger itself, and it gives way to the next start by the RUN in the record: the names in the two records are the same.
  - A new step a Windows router takes on the host enters `STOP` (`overlay/nat/stop.rs`) and is in the host ledger BEFORE it changes anything. One recorded after reads as the administrator's own setting to the next start, and stays on for good.
  - ⚠️ Its script outlives the daemon, so it looks for the daemon before each change, and a read-back that fails is never "nothing left": the ledger keeps the entry. Nor is an adapter with no IPv4 interface: unplugged, it still has an index, and it may forward again once it is back.
  - ⚠️ **A start undoes an earlier router beside itself, and only a router's setup and, for 20 s at most, its first join wait for it** (#5310, `overlay/nat/undo.rs`): a `Remove-NetNat` that comes late takes out the new instance, which has the same name. So its PowerShell has a bound and ends with the daemon (`undo::powershell`), and one that was ended at the bound still blocks the way (`undo::Way`): only a try that ended by itself says that nothing can come late.
- ⚠️ **A DNS rule of ours on Windows is known by its comment, never by its namespace** (#5223, `overlay/dns/ours.rs`, `docs/overlay-exit-nodes.md`): another program's rule can be for the same one.
  - The purge starts its `powershell` only where the registry shows such a rule. Whatever does not read is a doubt, and a doubt runs it: never turn an error there into "nothing left".
  - A new change of the rules holds `ours::CHANGES` while its program runs, and none starts once a stop has begun: a late one outlives the daemon and works against the next start's.
  - ⚠️ **None begins beside a purge, and nobody waits for one** (#3291): the overlay's bring-up and its loop are among the callers. `run_cmd` says `Step::NotStarted`, and `changes_go_on` pulls the tick that makes the change.
  - Its program is started through `run_change`, which puts it on the next start's record while it runs (#5236): a stop can come in the middle of it. The stop then starts a purge that waits for that program (`purge_behind_running_changes`), for no start need follow. Never start that one while a DNS change of this process can still begin: it would take that rule out.
- ⚠️ An exit reroutes the host's own inbound-reply traffic, so it breaks un-exempted SSH. Never run the exit field-test on a prod cluster node.

- ⚠️ **A step whose program was not started has not happened** (`start::Step::is_due`, or an error of `output_kept`): its record stays, no log line says it was done, and somebody in this process tries it again (`start::Again`, `start::later`, `nat::try_again_later`). A new caller that throws that answer away drops the only record of what is still on the host.

#### The daemon's own names (`docs/overlay-exit-nodes.md`, `crates/tunnel-core/src/ctl_dns.rs`)

- ⚠️ **A lookup can last for ever, so nobody may wait for another one's without an end** (#5385). On Linux nothing ends a `getaddrinfo` whose question a server took over TCP and never answered: "one at a time for a name" kept a device away from its server until a restart.
  - What is left behind has a bound (`fresh_after`), for each holds a thread and a socket. A dial of a connection to a server asks through `resolve_to_dial` and `ask_to_dial`, whose bound is the loosest: it is the way back.
  - The bound puts the next question off for minutes after hours of that, so a sign that the resolver answers (another network, an answer to any name) has one asked at once: `due_by_sign` (#5522). Whoever adds a way to ask or a kind of sign keeps its doubling, or a flapping network asks without a bound.
  - An older lookup that ends late never replaces a newer one's answer, and its failure puts nothing off.
- ⚠️ **A name is looked up on a thread of its own (`crates/os-lookup`), never by `lookup_host`, a connect by name or reqwest's own resolver**: those run on the runtime's blocking pool, and a stop waits 3 s for it. `lookup_gate` (`crates/agent-core`) fails on a new one.
  - A name of the daemon's own goes through `lookup_own`, one that somebody gave it through `lookup_given`, and an HTTP client comes from `crate::http_client::builder` or `roomler_node_core::http::builder`.
  - Left out, with its numbers in the doc: WebRTC's own lookups of its STUN and TURN names.
- ⚠️ **The address of before (`last_address.rs`, FR-171) is dialled only where TLS proves the server's name**, and only an open websocket makes it count: whoever is at that address now may say anything.
  - `ctl_dns` learns it (`reached`), so the control connection, `/derp` and the list of what an exit's default route leaves out have ONE source. A second store of the server's address would let them differ.
  - That list is asked for by the host and port that is dialled, never by `:443`.
- ⚠️ **That list follows the names at every pass of the exit's gate** (`ExitRoutingState::servers`): new addresses in first, those that left out last, 30 min after their last use (`SERVER_ADDRESS_KEPT`), and at most 16, of one answer too.
  - ⚠️ An address that only a lookup named never holds the exit back and never takes it down. The gate asks for the start's list, for what a connection stands on, and for the relays' addresses (`must`).
  - A new connection to a server that lasts holds `ws_connect::stands` for as long as it is open. Without it an exit's route takes over its address under it.
  - ⚠️ A private address from a lookup asked through the exit is left out on purpose: it means a machine on the exit's side, and a pin to the uplink would keep the control connection away for good.

#### MagicDNS on a Mac (`docs/magicdns.md`, "macOS: port 53 is the virtual machines'")

- ⚠️ **No socket of ours on UDP port 53, on any address** (#5308): macOS takes that port on every address for its virtual machines' names, leaves no log line we found when it is refused, and never tries again. The guests then have no DNS while we run.
  - The resolver is on 953 (`ServerPort` in both store keys) and 954, and the utun hands port 53 of our address to 954 (`dns_hand_over.rs`). `/etc/resolv.conf` names an address and no port, so 53 has to stay answered.
  - The hand-over sits inside `SystemTun`. A peer that sees this device may ask on port 53, as before: the ACL's port rules do not apply to the device itself. A peer's packet to 953 or 954 is dropped there, so there is one door.
  - A device around the utun forwards `TunIo::dns_hand_over` (`SplitTun`), or the resolver takes port 53 again.

#### Multi-org (`docs/multi-org.md`)

- **ONE multi-tenant daemon**, never N side-by-side installs.
- **The config's scalar identity stays the PRIMARY enrollment** (rollback-safe). Secondaries live in `[[orgs]]` with their own freshly-minted WG key, never a copy (cross-org pubkey correlation).
- **`rc:agent.update` is honoured only from the primary.**
- ⚠️ **Every legacy tenant shares `100.64.0.0/10`**: tenant A's and tenant B's `100.64.0.7` are the same address.
  - Carved blocks are disjoint by construction (uniquely-indexed `slot`, buddy-aligned starts; the index arbitrates concurrent claims, no lock).
  - Freed blocks are quarantined, never re-issued: a device that missed the migration still believes it holds an address there.
- ⚠️ **A secondary org enrolled on the device (`enroll --label`) starts no WS loop**: the daemon must be restarted. Signature: `last_seen_at == created_at` forever. A join pushed from the web app starts it in-process.
- ⚠️ **Every `[[orgs]]` loop begins and ends through `org_loops::OrgLoops`** (#5343, `docs/multi-org.md` §3). Never spawn `signaling::run` for an org elsewhere: two loops on one enrollment replace each other on the server every minute or few, and each time that org's sessions and mesh are cut.
- ⚠️ **One daemon per machine is enforced at `run`'s gate** (`start_gate`, #4280, `docs/multi-org.md` §2).
  - The machine's guard is taken before the start's purge of the overlay's routes, the LocalAPI pipe and the first connect.
  - A run that finds it held leaves with 8 (0 on macOS), having marked, saved and counted nothing.
  - New host-global work at start goes AFTER the gate, never ahead of it.

#### Relay links (`docs/overlay-communication.md`, UC-4)

- ⚠️ **A relay connection has ONE reader** (`transport/one_reader.rs`): a second loop on its `recv_from` takes every other datagram from the first. A new owner of what arrives there gets it from that reader, sorted, and never reads beside it.

#### Peer relays (FR-19)

- **A tenant-owned `roomlerd` forwards ciphertext between two nodes of the same tenant over UDP 3478**, the one port the symmetric-NAT corp population was measured to reach (41641 and the coturn band are dead for it).
- Four default-deny gates, each owned by a different party; every decision audited in `peer_relay_audit`.
- ⚠️ **It is a third `RelayKind` behind the existing `RelayConn` seam, not a new tier**: `is_direct()` reads any new tier variant as DIRECT, silently.
- ⚠️ **Serving and use are primary-org only**: a UDP listener is host-global, and a secondary org's admin must not mint onto the device owner's listener.
- ⚠️ **`static_endpoints` are public `ip:port` literals only**, checked at the route and at mint time: a server-pushed probe target is a port scanner run by every device in the tenant as SYSTEM/root.
- ⚠️ **Org relay engages on a ladder climb, not the mode flip**: a pair on a healthy DERP floor won't re-request until it churns.

#### Roomler SSH (`docs/roomler-ssh.md`)

- **SSH into any node by overlay address with no `sshd`, no bound port, no firewall rule**: `SplitTun` intercepts packets below the OS.
  - Not an elegance choice: binding `overlay:22` fails EADDRINUSE wherever sshd covers `0.0.0.0:22`, and a corp-managed laptop cannot have sshd at all. Interception also leaves nothing for an EDR agent to terminate.
- **Four default-deny gates; `ssh_enabled` alone grants nothing.** A session needs a server grant (`roomler ssh`) or a key in `ssh_authorized_keys`, the break-glass route, empty by default (#4325).
- ⚠️ **`-R` is deliberately not implemented**: it would make the device bind a listening socket, the one thing this design exists to avoid.
- ⚠️ **russh awaits a server handler inside the connection's read loop, so nothing slow may be awaited in one** (a person's answer #4620, a forward's dial #4641): it holds every channel of the connection, a shell included.
  - The handler decides (policy, allowlist, ceiling); a task waits, and it ends with its channel (the abort) or its session (`Handler::end`).
- ⚠️ **A granted session ends at its set time and as its access ends, with its commands, shells, transfers and forwards** (`SessionEnd::fire`, `agents/roomlerd/src/ssh_end.rs`): a new way to end one goes through it, and a new thing a session runs hangs on `SessionEnd::part`.
  - ⚠️ A Unix shell's pid is the id of its group and of its session, so the end signals by it only while the shell is not reaped (`PtyProcess::end`): after that the number may be another process's.
- ⚠️ **`direct-tcpip` reads `forward_acl` default-DENY, the opposite sense to the tunnel path that shares the struct.** A tunnel flow was already authorized by the server, but an SSH channel has no server in the path at all, so empty must mean nowhere or every session is a silent open pivot.
- ⚠️ **A key-list session with an unset `ssh_account_mode` authenticates and then runs nothing**, rather than quietly taking SYSTEM/root. An unparseable mode is a refusal, never a fallback.
- ⚠️ **On Windows a session's command runs in a kill-on-close job, and a Fleet RPC command never does** (`ExecRequest::session_owned`, #3303).
  - A lost session ends what it started, with no code running, because the kernel closes the handle as the daemon goes.
  - A Fleet RPC command may stop that daemon (`roomler exec … self-update`) and has to outlive it, so a job there would kill its own updater.
  - A one-shot that ends by itself has its job let go, or `ssh node 'Start-Process msiexec …'` would kill the installer's client a moment after it started, and a client gone that early rolls the install back (1603).
  - Neither is a simplification to make: `docs/roomler-ssh.md` § What outlives a session.
- ⚠️ **On Linux and macOS a deliberate stop ends what the open sessions run, in ONE place** (`session_stop.rs`, #5457): `note_stopping` begins it, `runtime_exit::shut_down` waits for it, and `run_end` says both for the ends with no stop.
  - A new way out of the daemon goes through one of those, and a new thing that a session runs enters the register.
  - An entry leaves the register BEFORE its leader is collected: after that the number may be another process's.
  - Under a systemd unit of ours it does nothing. The unit gives a program 90 s, and a kill after 1 s would take them away.
  - A Fleet RPC command never enters it, and a command that stops the daemon and has work left goes on in a session of its own (`in_its_own_session`).
- ⚠️ **An interactive pump can't hear its client go**: a shell at a prompt writes nothing that could fail.
  - So `channel_close` and `Handler::drop` fire an abort for a shell as they do for a command, and on it the pump returns without `wait`, which drops the pty. Awaiting `wait` there keeps the shell alive for as long as the daemon lives (#3303).
- ⚠️ **Session CONTENT is never recorded**: recording a terminal means shipping whatever the operator typed (passwords into `sudo`, `mysql -p`) off the host, which is the exact property this pillar exists to provide.
- ⚠️ **`ssh_audit` is the server's own decision (authoritative); `ssh_activity` is a claim by a host that may be compromised.** Two collections on purpose; join on `grant_id`.
  - **An empty activity result is not evidence of inactivity**: the device-owned `ssh_activity_log` defaults to off.

#### The socket budget (`docs/real-time.md`, "The sockets an identity holds on a pod"; FR-162)

- **A pod counts every socket by identity.** At `act` it ends a device's oldest control socket that has said no hello, once the device holds more of them than its number.
- **The newest is never refused and never the one ended.**
- **The key is the identity, never the address**: a whole office reconnects from one address after a roll.
- ⚠️ **A device's socket turns to working when its hello is READ**, in the one step `Permit::working()` takes under the table's lock, before anything registers. After the registration, a socket the budget had ended could first replace the device's live connection in the Hub.
- ⚠️ **The budget's end is heard at every wait between a device's refusal check and its hello**: the upgrade's database write (`unless_budget_ended`) and the hello wait.
  - A new wait there that does not hear it holds an ended socket open for the whole wait, and a slow database is when a daemon gives an attempt up and dials again.
  - The write itself is never dropped half done: it goes on to its answer on its own task.
  - Only the hello wait ENDS a socket on the budget's word (`hello_under_budget`). It reads a hello that has already arrived first, so a socket ended with its hello read is counted.
  - The row's read that decides a refusal comes first and does NOT hear the budget's end: the typed goodbye is what stops a refused device's dialing.
- ⚠️ **A socket the budget ended is DROPPED, and NOTHING is written to it**: no close frame, and no typed `rc:goodbye`.
  - A daemon reads a close frame as a CLEAN end: its backoff goes back to 1 s and it dials again with no wait, so a device whose sockets a pod keeps ending would dial that pod without a pause.
  - A dropped connection is a failed attempt to a daemon of every version, and its reconnect ladder paces the next dial (a wait of 1 s or more, doubling to 60 s).
  - A goodbye is wrong for a second reason: every one a daemon knows ends its sessions' peers, two of the three make it exit, and one of a new kind is a frame an older daemon cannot decode.
- ⚠️ **`ended_then_worked` is a sign, not a measure**: it holds attempts given up after their hello was sent, and it does not hold a hello still on its way. The gate for turning a number on is `would_end_then_worked` at `shadow`, which counts a marked socket whose hello is read at any later time.

#### Fleet RPC (`docs/fleet-rpc.md`)

- **`roomler exec` runs over the agent's existing control WS, deliberately not the overlay**: the diagnostics this exists for are most needed when the mesh is broken.
- Four independent default-deny gates. The last (`exec_enabled` on the device) is the only refusal that survives a compromised server.
- ⚠️ **Who runs a command**: root under systemd. On Windows, SYSTEM in session 0 through the device's service once an administrator anchored it (FR-94: `roomlerd anchor create`, elevated); otherwise the process that holds the agent socket, the console-session worker, which is the signed-in user on an attended install and SYSTEM in SystemContext mode.
- ⚠️⚠️ **On the SYSTEM path the service takes nothing but a request id from the worker** (the user's process): the command is claimed from the server with the anchor's own credential, and the result goes back to the server, never to a local pipe. Nothing the signed-in user can write may decide what SYSTEM runs; `docs/fleet-rpc.md` § Privilege.
- ⚠️ **A caller awaits this frame, so unlike `Goodbye`/`UpdateNow` it must gate on `AgentCaps.rpc` containing `exec`** (412 otherwise): pushing to a pre-feature agent would hang the caller until its deadline.
- ⚠️ **`roomler exec` re-splits argv**: Windows targets need ONE quoted argument, and `;` never `&&`.
  - On a host that restarts its own service it answers "no answer from the device within 45s": the command ran. 45s = the timeout (30 s by default) + 15 s of grace (`RESULT_GRACE`); 80s where the device's exec consent mode is not `auto`, which adds `CONSENT_GRACE`'s 35 s (`crates/modules/fleet/src/agent_exec.rs`).

#### Remote configuration (`docs/remote-config.md`)

- **Design constraint: make the device remotely configurable without making it server-configurable.** Resolution: a device-owned `remote_config_enabled`, default OFF, structurally absent from `DesiredConfig` (a test asserts it never appears in a serialised request).
- **A device converges on connect**, so an offline device takes the same code path as an online one. A save also nudges a connected device with the same frame, best effort (FR-132 P1b).
- ⚠️ **The device has no revision check**: `apply` writes whatever frame arrived last, in every released agent.
  - So every `rc:agent.config` goes through `Hub::push_desired_config`, which never sends a connection a revision at or below one it already carried. Never `try_send` this frame directly: a stale connect-path read would put the device back on a config the operator replaced.
- ⚠️ **The device REPORTS BACK.** Without it, *applied / applied-pending-restart / refused-not-opted-in / refused-secondary-org / never-arrived* are ONE state on screen, and each has a different fix. **Compare revisions, not just outcomes.**
- ⚠️ **Local edits are live too** (`adopt_local`): making a server push live while the owner's own edit waited for a restart inverts the very property gate 4 exists for.
- ⚠️ **Remote configuration never restarts a daemon**: exiting an orphan `roomlerd run` host takes it permanently offline. The one restart path is LOCAL (LocalAPI `RestartDaemon`: "Apply now", `roomler restart`, FR-84 D3), and it refuses unless it can PROVE a supervisor (`agents/roomlerd/src/supervision.rs`).

#### Linux root daemons resolve `/etc/roomler/config.toml` (rc.435, `docs/installation.md`)

- ⚠️ **`systemctl is-active` reads inactive while such a host is perfectly healthy** (the live daemon is an unmanaged orphan). Check `pgrep -x roomlerd` and `roomler peers`, and never "restart to fix" on that basis.

#### Declared tunnel routes

`roomlerd` supervises forwards/SOCKS5 listeners declared as `[[tunnel_routes]]` in its config, reconciled into hub flows on every start (`docs/tunnel-install.md` §6).

#### WebRTC peers

⚠️ **A WebRTC peer MUST be `close()`d: dropping it frees NOTHING.** Its UDP sockets are owned by tasks the ICE agent spawned, not by the struct, so an `Arc` drop leaves every one of them live.

- This once consumed the entire ephemeral port range and took host DNS down while `ping 1.1.1.1` stayed at 3 ms. That signature (names unresolvable, IPs fine) is socket exhaustion, not a DNS-server problem.
- Full note and diagnostic one-liner: `docs/tunnels.md`.

#### Overlay ACL (the open Known Issue in `docs/known-issues.md`, with its invariant)

- **[LOW]** [2026-08-03] Overlay ACL is feature-complete but not field-proven under `enforce`.
  - ⚠️ **`ingress_rules` is `Option`; never collapse `None` and `Some([])`.** `None` = no ACL compiled (fall back to the coarse scope). `Some([])` = deny.
  - ⚠️ **A rule that cannot be read grants nothing, and takes nothing else with it** (`AccessRules`, #5564). It is never an error for the network, and an org left with no readable rule is never one without rules: `acl_mode` decides that, not their number. Both places that read the rules go through it.
  - Rules ship ONLY under `enforce`, so `warn` can never cause a node to drop. Flip a tenant to `warn` first and read `rx_denied` before cutting over.

#### Tunnel CLI `self-update`

- **Requires the artifact's `.asc` against the pinned key on every OS** (`pgp_verify`, in `crates/tunnel-core`; FR-97 P6b, shipped in `tunnel-v0.4.149`).
- ⚠️ **It shares the PGP check, NOT `code_signature.rs`**: WinTrust stays in `roomlerd` (tunnel-core is on `windows-sys` 0.61, the agent on 0.59), and no OS needed it, because Windows takes the same `.asc` check.

#### The Windows machine folder, by handle (FR-145)

- **SYSTEM, or an elevated process, acts below the machine's `%ProgramData%\roomler` only through `machine_tree::HeldPath`:**
  - each folder opened below the handle above it, never through a link, its final path checked;
  - what it makes sealed when made;
  - a write is a fresh file renamed in by handle;
  - a removal deletes what the same walk opened.
- ⚠️ Never check a path, then act on it.
- ⚠️ **`machine_folder_gate` (a test in `crates/agent-core`) fails on a new write by path in the machine folder.** One that must stay by path gets a `BY_PATH` row naming its file, its function, its writes and its reason, never a folder or a module (FR-145 D8).
- The walk, the seals, the leaf policy and the gate: `docs/security-baseline.md`.

#### Another program that has a file open

⚠️ **On Windows our program never waits for another program that has a file open** (`crates/no-wait/src/lib.rs`).

- An open in the machine folder, and one of our own program's file, goes through `no_wait` or `HeldPath`. It answers at once or by its deadline, and "held" is an answer of its own: never "absent", "refused" or a failure that counts.
- ⚠️ **What waits for a held file waits alone**, in a task or a thread of its own, and nothing else is made to wait behind it (`companion::host_startup_with`, `once_clean`).
- ⚠️ **"Held" is no "no" that lasts.** What is kept from an answer (a `Once`, a cached flag, a withdrawn route offer, a value that is then written) is kept only from a real one, and the question is asked again: `nat::Unproven::NotAsked`, `StraySweep`, `NetdSwitch`, `until_settled`.
- ⚠️ **A config in use is neither missing nor damaged** (`config::is_in_use`): no load takes its `.prev`, which can be an older enrollment. A caller that writes the file, or keeps the answer, reads with `read_if_free`, never `read_if_present` or `load(..).ok()`. What was just saved is handed on, not read back (`org_join::SpawnOrg`).
- ⚠️ **What a file is read, written or appended through is open twice (`no_wait::Twice`, `beside`), and a delete, a rename or a DACL set by its handle goes through `no_wait::change`.** One of those that is "held" has left the file as it was. Drop the second open before a change: it counts as another program's there.
- ⚠️ **A start of a program, ours or not, opens its file first and keeps it open across the start** (`no_wait::spawn_kept`, `output_kept`, or `no_wait::keep` around another call), so the program is named by its full path (`no_wait::windows_tool` for one of Windows). In `tunnel-core` that is `crate::start`: `system_command` with `output_kept` or `spawn_kept`. `program_gate` (a test in `crates/agent-core`) fails on a new start without it. One that needs none gets a `WITHOUT_KEEP` row naming its file, its function and its reason.
- ⚠️ **The service host keeps `roomlerd.exe` and its libraries open while it runs (`supervisor/our_program.rs`, `no_wait::keep_open`), and those opens share everything.** One that did not share deletion would leave an update waiting for a restart of Windows. A library that the package brings goes into `held_files::PROGRAM_FILES`, and is kept with the others.
- ⚠️ A test that has such a file open itself calls what it tests through `test_support::within`, which has a time limit.

#### Request bounds

⚠️ **Every request the daemon's crate and the tunnel CLI send has a bound, and the one builder sets it (#4865, #4869).**

- `roomler_node_core::http::builder` takes a `Bound` (the whole request, and its connect phase). It is the only place `crates/agent-core` or `agents/roomler-cli` builds a reqwest client or sets a timeout: `request_gate.rs` parses both trees and fails on either anywhere else.
- A new request states its own bound in a `const` beside it; there is no unbounded `Bound`.
- The enrollment's client had none: on a network that accepted the connection and never answered, `roomlerd enroll`, a re-enroll, a pushed join and the companion's enroll waited forever; so did `roomler enroll`, `roomler self-update` and the mesh's roster fetch, which the mesh's start waited for (it now runs beside the accept loop).
- A caller passes a failed enrollment through `enrollment::explained` with where it was asked (`Asked`), and `roomler enroll` through its own `late_enrollment`.
  - One that ran out after its request was sent (`!reqwest::Error::is_connect()`) may have spent its single-use token, and its words say so; one that ran out connecting sent nothing (`docs/installation.md`, #4865; `docs/tunnels.md`, #4869).
