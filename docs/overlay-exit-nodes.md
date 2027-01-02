# Overlay exit nodes (default-route egress)

> Cross-ref: the L3 overlay mesh is part of the remote-control / tunnel
> subsystem ([`docs/remote-control.md`](./remote-control.md),
> [`docs/agent-tunnel-architecture.md`](./agent-tunnel-architecture.md)). This
> doc covers **exit nodes** — the Tailscale-style feature where one mesh peer
> routes another peer's *entire* internet egress. Related overlay docs:
> [`overlay-wfp.md`](./overlay-wfp.md) (Windows firewall override).

## What it is

An **exit node** is a mesh peer that forwards a **client's** whole internet
egress — `0.0.0.0/0` **and** `::/0` — out through *its* uplink, so the client
appears on the internet from the exit node's IP (and resolves DNS from the
exit's vantage). This is the Tailscale "exit node" model.

Feature-gated on **`overlay-l3`** (the OS-TUN carrier); **default-OFF**. The
userspace `overlay-netstack` device has no OS routing table: as a client its
exit carries only what its SOCKS5 front dials ([below](#a-netstack-client-fr-97-p0c-3)),
and it never serves as one. Everything else below is `overlay-l3`.

The design's north star is **"never self-wedge."** A client that routes all
egress through a peer can trivially cut off its own control channel (the
WebSocket to roomler.ai) and the WireGuard carrier itself — so the whole
feature is built around *exemptions* and a *safety gate* that refuses to install
default routing unless the escape hatches are provably in place.

## The three roles

Setting up an exit node touches three parties. All config lives in the agent's
`config.toml` (no env-var overrides for these keys).

### 1. The exit node (offers egress)

```toml
overlay_enabled          = true
overlay_exit_node_enabled = true      # OFFER to be an exit node
```

`overlay_exit_node_enabled` makes `AgentConfig::effective_overlay_advertised_routes()`
union `0.0.0.0/0` into what the node advertises to the coordination server.
Advertising `/0` is **just an offer** — it does nothing until an admin approves
it (below), and a generic advertised `/0` is *inert on every client* (see
[Safety model](#the-self-wedge-safety-model)).

When a client actually uses the exit, NAT engages automatically on the exit
(Linux: `iptables` MASQUERADE for the overlay CIDR + `FORWARD -i roomler0
ACCEPT` + established-return, `net.ipv4.ip_forward=1`; IPv6: `ip6tables`
MASQUERADE for the overlay ULA + forwarding + `accept_ra=2` so the host keeps
its own v6 default). Windows uses WinNAT (v4 only — see
[Platform support](#platform-support)).

The offer follows what that setup did (#3562): a setup that leaves the exit
unable to serve withdraws `/0` and the subnet routes, with the failing step as
the reason, and is retried until it comes up; and the exit tells its clients
whether it serves IPv6. See
[The offer follows the setup](#the-offer-follows-the-setup-3562).

### 2. An admin (approves it)

```
PUT /api/tenant/{tenant_id}/overlay-node/{node_id}/exit-node   { "enabled": true }
```

(UI: **Admin → Overlay → Subnet routes**, the exit-node toggle, gated on the
node having advertised `/0`.) This calls the DAO `set_exit_node`, which does
**two** things:

1. sets `is_exit_node = true`, and
2. adds `0.0.0.0/0` to the node's **`approved_routes`** — the *data-plane
   signal* the mesh actually acts on.

`approved_routes` is the source of truth: the server only propagates the exit
`/0` into peers' netmaps when it's in `approved_routes`, and this admin path is
the **only** way a `/0` gets there — the per-CIDR `set_approved_routes` rejects a
bare `/0` (guard **A6**). A direct DB edit of `is_exit_node` alone is *not*
enough; you must also set `approved_routes`, and the coordination hub only
re-reads a node when it (re-)joins.

### 3. A client (opts in to use it)

```toml
overlay_enabled  = true
overlay_exit_node = "buildhost"   # the exit node's name (or wg-pubkey hex)
```

This is distinct from the offer flag: `overlay_exit_node` is the client saying
"route my egress through that peer." The agent resolves the selector to a peer
and only installs default routing when the peer is **present + carriered +
admin-approved** (its netmap carries `/0`).

> **Prefer the node-id hex for long-lived configs.** A *name* is not a stable
> identity: removing a device from the fleet releases its MagicDNS name back to
> the network, so the same label can later belong to a different machine — and
> following it would silently move this host's entire internet egress. Once a
> name selector has resolved, the agent PINS that node for the daemon's
> lifetime; if the label later resolves elsewhere it withholds default routing
> and reports `exit-node name now resolves to a DIFFERENT machine` in
> `roomler status`. A node-id hex selector is unambiguous and never drifts.

## How it works end-to-end

```
exit:   overlay_exit_node_enabled=true  ──advertise /0──▶  roomler.ai
admin:  PUT …/exit-node  ──is_exit_node=true, approved_routes+=/0──▶ hub
client: overlay_exit_node="buildhost"
          │  resolve peer "buildhost" in netmap (name|hex)
          │  peer present + has a live carrier + /0 in approved routes?     ──no──▶ WITHHOLD (egress stays local)
          │  pin carrier/control exemptions (/32 + /128 via original gw)    ──any fail──▶ WITHHOLD
          ▼  all exemptions pinned →
          install split-default:  v4 0.0.0.0/1 + 128.0.0.0/1  → exit peer (wg allowed_ips + OS routes)
                                  v6 ::/1 + 8000::/1           → overlay NIC (crypto-router → v6_exit peer)
          steer DNS "." → local resolver / upstream  (captured by split-default → resolves from exit)
          route-guard re-asserts the /1s + DNS on OS route events + a 30 s heartbeat
```

The **split-default** is two `/1` halves rather than a literal `/0`. A `/1`
beats the kernel's `/0` default route but *loses to any more-specific route*
(a `/24` LAN, a CNI pod CIDR, a pinned `/32` exemption). So intra-LAN,
intra-cluster, and exempted traffic stay on the real uplink; only what would
have hit the default route reroutes through the exit.

## The self-wedge safety model

```mermaid
flowchart TB
    OPT["client opts in:<br/>overlay_exit_node = name|hex"] --> RES["resolve BEFORE any routing change:<br/>server IPs · coturn IPs · exit's WG endpoint"]
    RES --> PIN["pin /32 (/128) HOST EXEMPTIONS<br/>via the original gateway"]
    PIN --> OK{"every required<br/>exemption installed?"}
    OK -->|no| WITHHOLD["WITHHOLD default routing<br/>ExitNodeStatus.withheld_reason set<br/>normal mesh keeps working"]
    OK -->|yes| SPLIT["install split-default via the TUN:<br/>0.0.0.0/1 + 128.0.0.0/1<br/>(v6: ::/1 + 8000::/1)"]
    SPLIT --> DNS["steer DNS to the exit's vantage<br/>(NRPT / resolvectl — no leak)"]
    SPLIT --> GUARD["route-guard re-asserts every 2 s"]
    CRASH["hard exit / crash"] -.-> HEAL["boot reconciler + purge_exit_routes()<br/>remove any stale /1 split"]
```

The split-default (`/1` + `/1`) out-specifics the OS default route without ever
*replacing* it — removing the two halves instantly restores normal routing.

Four layers, each defending against a different way to cut yourself off:

- **Exemptions first.** Before *any* default route is installed, the client
  pins host-route exemptions (`/32` v4, `/128` v6) via the **original default
  gateway** for every endpoint the tunnel itself needs: the coordination
  server IP(s) ([they follow its name](#the-servers-addresses-follow-its-name-fr-171))
  and every relay carrier's coturn IPs. A direct (same-subnet)
  carrier is on-link and needs no exemption. This keeps the control WebSocket
  and the WG carrier off the exit path so they can't loop.
- **The withhold gate.** The split-default is installed **only if every
  required exemption pinned successfully.** Not required is an address of the
  server's that only a lookup has named
  ([below](#the-servers-addresses-follow-its-name-fr-171)). If discovery failed or a pin errored, the
  client *withholds* — egress stays on the local uplink — and surfaces a
  reason (`roomler status` → `exit node <sel> (withheld — <why>)`), logged once
  per reason-change. It never installs a half-configured reroute.
- **Generic `/0` is inert (A1).** The normal `install_subnets` path strips
  default routes from **every** peer's allowed-ips + OS routes. Only the peer
  you *explicitly chose* via `overlay_exit_node` **and** that is admin-approved
  gets the split-default. A stray advertised `/0` from any other peer can never
  wedge a client.
- **Route-guard (A7).** OS route-change events (Windows `NotifyRouteChange2`,
  Linux `ip monitor route`) trigger an immediate re-assert of the
  split-default `/1`s (and a DNS-steering re-evaluation) the moment a
  competing route-write lands — so a transient flap or a VPN client's route
  grab can't silently drop egress. The blind tick is a 30 s belt-and-braces
  heartbeat while the subscription is live (`…_ROUTE_TICK_SECS` overrides;
  `2` = the pre-demotion cadence) and returns to 2 s automatically if the
  subscription is unavailable or dies. Kill-switch:
  `ROOMLERD_OVERLAY_ROUTE_EVENTS=0` reverts to the 2 s tick-only guard.

**The adapter is read before the first split-default goes in** (#5255,
`OverlayRuntime::run`): the task that reads it and the one that sends its packets
start ahead of the start's first `reconcile_exit_routing`. Behind the routes that
call makes the DNS change, which runs programs of the OS, on a busy Windows PC for
minutes. Beside a purge or a DNS change of the start before it is not started, and
the loop makes it as soon as that has ended (#3291): until then the routes are in and
`roomler status` says that DNS is not steered. Through 0.4.260 the
adapter was read only after it, so with MagicDNS off and an exit reached directly
a start left the PC without internet for that long.

Teardown is symmetric: a clean exit reverts everything; an unclean exit
self-heals because the OS default route is *never deleted* (the `/1`s just
shadow it) and Linux `dev`-scoped routes auto-cull when the TUN disappears. See
[Crash-safety](#crash-safety) for the Windows nuance.

## IPv6

IPv6 egress (S3b) is real, not a fallback. A single `Router.v6_exit` sends all
**global** v6 (`is_global_v6_dst` = strictly `2000::/3`) to the chosen exit
peer; ULA, link-local, multicast, mapped, etc. **drop fail-closed**. The
v4/v6 gates are **independent**: v4 activates on v4 exemptions, v6 on v6
exemptions — a v6 hiccup can't regress v4, and vice-versa. When v6 can't be
made safe, v6 stays **fail-closed** (global v6 is dropped rather than leaked
around the tunnel): the client cannot pin its v6 exemptions, or its exit says
it serves IPv4 only. Until #3562 a client could not know the second: through a
Windows exit its global v6 went into the tunnel and was dropped at the exit,
while `roomler status` said `v6 on`. Now the exit states it (`exit_serves_v6`,
[below](#the-offer-follows-the-setup-3562)), and the client keeps v6
fail-closed and says why: `active, v6 fail-closed: the exit serves IPv4 only, …`.
The WG carrier is v4-only (webrtc-rs TURN is v4-only), so v6 rides *inside* the
tunnel; MTU is 1280 (the v6 minimum; a full packet is up to 1,382 B on the wire, #2819).

## The offer follows the setup (#3562)

FR-97 P0b decides the offer from a probe that runs before the first join
(`nat::gate_offer`): a host that cannot forward or NAT offers nothing. The
setup itself runs later, after the first netmap (`nat::enable`,
`crates/tunnel-core/src/overlay/nat.rs:137`), and until #3562 nothing read what
it did. A setup that failed left the exit offering `/0` with nothing behind it,
and every client that took it lost its internet. The setup now reports a
`SetupOutcome` (`nat.rs:454`): IPv4 either came up or names the first step
that left it dead (`SetupStep`, `nat.rs:392`), and IPv6 is served or not. The
offer follows it.

```mermaid
flowchart TD
    P["probe, before the first join<br/>nat::gate_offer"] --> J["join: the probed routes"]
    J --> NM["first netmap"]
    NM --> E["nat::enable: forwarding + NAT<br/>for the probed routes"]
    E --> O{"IPv4 came up?"}
    O -- yes --> K["offer the routes; an exit states<br/>exit_serves_v6 = what its setup served"]
    O -- "no: the failing step" --> W["withdraw /0 and the subnets<br/>reason = the step's own words<br/>revert the failed setup"]
    W --> T["retry after 30 s · 2ⁿ, at most 30 min,<br/>once the revert has finished"]
    T --> E
    K --> CH{"routes, failing step or<br/>IPv6 statement changed?"}
    W --> CH
    CH -- yes --> RJ["re-join at once, then srflx,<br/>relayed endpoints, a netcheck"]
    CH -- no --> Q["nothing sent"]
```

### What withdraws the offer

Only what leaves the exit's IPv4 dead. A failure that degrades one route keeps
the offer, as it always did, with a WARN.

| Platform | Withdraws (`SetupStep`) | Keeps the offer | Where |
|---|---|---|---|
| Linux | `net.ipv4.ip_forward` reads 0 after `sysctl -w` (`Forwarding`); the MASQUERADE rule fails (`Nat`); a FORWARD rule fails and the chain's policy drops (`ForwardChain`) | a FORWARD rule fails under an ACCEPT policy (forwarded traffic passes anyway), or under a policy that cannot be read: never withdraw on a guess. `ip_forward` that cannot be read is no failure either | `linux_v4_outcome` `nat.rs:870` |
| Windows | the overlay adapter, a default route's egress adapter, or every route's egress adapter does not forward (`Forwarding`); `New-NetNat` refused a block that no other active WinNAT instance's prefix contains (`Nat`) | one subnet route's egress refuses forwarding (a VPN miniport): that route stays degraded; a refused block that another active instance's prefix contains is translated by that instance | `windows_forwarding_dead` `nat.rs:779`, `winnat_uncovered` `nat.rs:824` |
| macOS | `net.inet.ip.forwarding` cannot be set (`Forwarding`); our pf anchor does not load (`Nat`); `pfctl -E` returns no token (`PfEnable`) | the IPv6 forwarding sysctl fails: IPv6 is not served, IPv4 is | `serve` `pf.rs:606` |

The reason names the step and, where a command failed, that command's own
first line of stderr, bounded to 200 characters (`SetupFailure::reason`). It
shows on the admin row and in `roomler status`, where the probe's reason does.

### Retry and re-offer

| Rule | Where | Why |
|---|---|---|
| The failed setup is reverted first, off the select loop, and its retry starts only once the revert has finished | `runtime.rs:3251` (the retry arm), `pending_revert` | WinNAT skips an identical prefix and pf reuses the anchor's name: a retry over a half-reverted setup would stack rules that one revert cannot undo |
| A retry waits 30 s · 2ⁿ, at most 30 min, minus up to 20 % jitter, and runs only while the offer is withdrawn | `nat_retry_delay` `nat.rs:527` | A host that keeps failing costs one setup per half hour, and a fleet does not retry in step |
| (Windows) What an earlier router left is still to be undone: the host is not asked, nothing is offered, and the reason says so. As soon as that is done the retry is due, with no backoff. A setup that such an undo comes between says the same (`SetupStep::EarlierRouter`), and `ROOMLERD_ROUTE_OFFER_UNPROBED=1` does not override it | `Unproven::EarlierRouter`, `nat::way_is_clear`, `OfferTracker::way_cleared` | A late removal would take the new WinNAT instance out: [below](#a-start-undoes-an-earlier-router-beside-itself-5310) |
| (Windows) A probe whose program another program has open was not asked. Nothing is offered then, and the reason says that the device checks again. The first join does not wait for it: the probe is asked again right after the first netmap, and then ever less often until it answers. Its yes runs the setup, and the re-join carries the routes; its no withholds them, as at the start | `Unproven::NotAsked`, `try_again`, `OfferTracker::on_retry` in `nat.rs`, `start::Again` | A question that was not put says nothing about the host |
| A re-join goes out only when the routes, the failing step or the IPv6 statement change; a new reason text alone never sends one | `OfferTracker::on_setup` `nat.rs:701` | A command's stderr can differ from run to run, and every join rehydrates the node's row |
| Every re-join is followed by what the server's rehydrate wipes: srflx (the keepalive task's own advert, else the startup snapshot), the relayed endpoint union, and a fresh netcheck | `rejoin_plan` `runtime.rs:5076`, shared with the control-WS Reattach (which sends no netcheck) | A join is an update on the server, and its rehydrate clears srflx, the NAT type, the dialer bit, the relayed endpoints and the measured capability vector |
| `ROOMLERD_ROUTE_OFFER_UNPROBED=1` keeps the offer whatever the setup did: no withdrawal, no retry, the partial setup kept | `OfferTracker::new` | The probe's own kill switch now covers the setup too |

### The exit states whether it serves IPv6

| The node | `exit_serves_v6` in its join | Where |
|---|---|---|
| Offers no default route, or its IPv4 setup failed | absent | `offer_after_setup` `nat.rs:488` |
| An exit, before its setup has run (its first join) | `false` | `OfferTracker::new` |
| A Linux exit | `true` only when the ip6tables rules went in, `net.ipv6.conf.all.forwarding` reads 1, and a usable `::/0` sits on a device other than the overlay that holds a global address (ip6tables applies its rules on a v4-only host too) | `linux_v6_outcome` `nat.rs:933`, `has_v6_uplink` `nat.rs:902` |
| A Windows exit | `false`: WinNAT has no IPv6 API | `WINNAT_SERVES_V6` `nat.rs:743` |
| A macOS exit | `true` only when an unscoped v6 default exists, the IPv6 forwarding sysctl took, the loaded anchor carries an `inet6` translation, and IPv4 came up | `served_v6` `pf.rs:167` |
| Any node with `ROOMLERD_EXIT_V6_STATEMENT=0` | absent | |

The field rides `rc:overlay.join` (`crates/remote_control/src/signaling.rs:1771`),
is stored on the node's row as sent (`crates/remote_control/src/models.rs:8034`;
the rehydrate `$unset`s it for a join that states nothing,
`crates/services/src/dao/overlay_node.rs:394`), and reaches every client in its
netmap peer (`crates/remote_control/src/signaling.rs:4311`, `to_netmap_peer`
`crates/modules/network/src/overlay.rs:3476`). Absent stays absent on every
hop: never `null`, never read as `false`.

A client decides with `v6_egress` (`crates/tunnel-core/src/overlay/runtime/route_guard.rs:472`):

| The exit says | The client pinned its v6 exemptions | IPv6 through the exit | `roomler status` |
|---|---|---|---|
| nothing (an exit from before #3562) | yes | on, as before | `active, v6 on, …` |
| nothing | no | fail-closed | `active, v6 fail-closed: no v6 uplink to exempt the coordination server, …` |
| `false` | either | fail-closed | `active, v6 fail-closed: the exit serves IPv4 only, …` |
| `true` | yes | on | `active, v6 on, …` |
| `true` | no | fail-closed | `active, v6 fail-closed: no v6 uplink to exempt the coordination server, …` |

The exit's "no" wins over a missing pin: it is the stable reason, the one an
operator can act on. A statement that changes under a live client is followed
at the next reconcile, both ways. The reason reaches `roomler status` through
`ExitNodeStatus.v6_withheld_reason` (`crates/localapi/src/lib.rs:104`), worded
by `exit_node_state` (`agents/roomler-cli/src/localclient.rs:3240`); a netstack
client states none, since it carries no global IPv6 at all.

### Deploy order

| First | What happens | Why it is safe |
|---|---|---|
| The agent release | An older server drops the unknown field, so every client keeps today's rule. A withdrawal's re-join is handled by every server since FR-97 P0b: it reaches the admin row and the peers at once | Nothing a client reads changes until the server carries the field |
| The server image | Older agents state nothing: the row keeps no field, and the netmap carries none, so today's rule holds. After the promote every agent reconnects, and its join carries its current statement | Absent never collapses into "no" |

Not covered: a breakage after a setup that succeeded (another program flushing
iptables, removing the WinNAT instance, or beating pf's re-assert) is not
re-checked, and an IPv6 uplink that appears or goes after the setup keeps the
statement the setup made until the next setup.

## DNS steering (no leak)

While an exit is active, the client re-points the OS **catch-all** (`"."`) so
DNS resolves from the *exit's* vantage instead of the local uplink's — otherwise
you'd egress via the exit but still leak your queries to your ISP's resolver.

The mechanism reuses what's already there — **zero new wire or model fields**:

- **MagicDNS on** (tenant `magic_dns_domain` set): point `"."` at the node's
  own MagicDNS resolver (`self_v4`). Its upstream forward is ordinary egress,
  captured by the split-default → resolved from the exit.
- **MagicDNS off**: point `"."` directly at the configured upstream — again
  captured by the split-default.
- **Linux**: `resolvectl dns roomler0 <that address>`, then `resolvectl domain
  roomler0 ~.` (plus the magic domain when set).
  Per `systemd-resolved(8)`, an explicit `~.` routing domain is the
  best-matching route and wins over a `DefaultRoute=yes` physical link — so we
  do **not** need to demote the physical link. A write replaces what the link
  had, and the MagicDNS zone is on the same link: both steers go through one
  place (`crates/tunnel-core/src/overlay/dns/link.rs`), which writes the whole, so
  neither takes the other out, and [writes it again](#linux-the-links-settings-are-written-again-5363).
- **Windows**: a `.`-root NRPT rule tagged `roomler-exit-dns` (idempotent
  pre-add clear; the tag scopes purges so we never clobber foreign NRPT rules).
- **macOS** (FR-97 P1c): a dictionary in the SCDynamicStore,
  `State:/Network/Service/roomler-exit-dns/DNS`, with
  `SupplementalMatchDomains = [""]`. The empty match domain makes it resolver
  #1 for every name, while the MagicDNS zone (its own key, below) keeps its
  names. Every key is a **temporary** value of one session the daemon holds
  for its whole life, so configd removes them when the process ends, however
  it ends: nothing for a boot purge to find. `ROOMLERD_MACOS_DNS_STEER=0`
  turns it off. With MagicDNS on, both keys carry `ServerPort 953` (#5308):
  port 53 is macOS' own, for its virtual machines. `/etc/resolv.conf` then
  names our address without a port, and the utun hands port 53 to the resolver
  ([why](magicdns.md#macos-port-53-is-the-virtual-machines-5308)).

```mermaid
flowchart LR
    D["roomlerd: one SCDynamicStore session<br/>(a thread owns it; keys added TEMPORARY)"]
    D --> Z["State:/Network/Service/roomler-dns-utunN/DNS<br/>Supplemental [magic domain] → self_v4, ServerPort 953<br/>NoSearch = 1"]
    D --> X["State:/Network/Service/roomler-exit-dns/DNS<br/>Supplemental [&quot;&quot;] → target"]
    Z --> C["configd → scutil --dns"]
    X --> C
    K["crash / kill -9"] -.->|"session gone: configd drops<br/>both keys in 1–3 s (measured)"| C
```

| Measured on a tart Mac before the code (an unreachable resolver as the oracle) | Result |
|---|---|
| a zone key, `SupplementalMatchDomains = [apple.com]` | `www.apple.com` stopped resolving, `www.google.com` still resolved; no search-list entry with `NoSearch = 1` |
| a catch-all key, `[""]` | became resolver #1; `www.apple.com` stopped resolving |
| the holding process SIGKILLed (one key, then two in one session) | each key gone within 1–4 s; resolution back |
| the same key written WITHOUT the temporary flag | survived its writer |
| a service with `OverridePrimary` (the other VPN-client shape) | no effect on the resolver, and none on the default route either |

Steering is gated on the local resolver having **actually bound** its socket —
we never point `"."` at a dead resolver (which would black-hole all DNS). Status
shows in `roomler status` (`… DNS steered` / `DNS NOT steered`).

### Linux: the link's settings are written again (#5363)

systemd-resolved keeps a DNS server and some domains for each link, and anybody
with root can change them. The daemon wrote its own once, so what another program
took off the overlay's link stayed away until the daemon's next start, while
`roomler status` went on saying `DNS steered`. The names of the zone were not
found then, and every other name was asked over the usual link while the
connections went through the exit.

`Asked` (`crates/tunnel-core/src/overlay/dns/link.rs`) is now the one place that
says what the daemon wants on a link: the MagicDNS zone's part, and the exit's. The
first write, a revert and a write behind a loss all take its lock, and each writes
what is wanted at that moment. A part that is let go leaves it before the program
that takes its settings off starts, so nothing comes behind a revert.

```mermaid
stateDiagram-v2
    [*] --> Ours: first write
    Ours --> Gone: another program or a person took it off
    Gone --> Ours: written again (2 s after it was seen)
    Gone --> EachTime: 5 writes within about a minute, and none lasted
    EachTime --> EachTime: a write that does not last doubles the wait, up to 10 min
    EachTime --> Ours: a write stands
    Ours --> Away: systemd-resolved stops
    Away --> Ours: it is back, and is told once if it kept nothing
```

| Question | Answer |
|---|---|
| When does it look? | Every 5 s, a thread for each link compares the bytes of `/run/systemd/resolve/netif/<index>`, systemd-resolved's own file of the link, with those of the last look. The file is private data, so only when it is another one does `resolvectl` say what stands. Nothing runs for a packet or on the control connection |
| What counts as a loss? | Our server, or one of our domains, is not among what the link has. What somebody **added** is left there |
| How often is it written again? | The first time about 2 s after the loss was seen. A write that does not last doubles the wait for the next one: 4, 8, 16, 32 s and so on, up to ten minutes. It goes on for as long as the other program does. Ten minutes of standing make a loss a first one again ([the limit](#the-limit-and-why-it-is-ten-minutes)) |
| What does the log say? | One INFO for each write, under `tunnel_core::overlay::route_guard`. One WARN once five writes did not last, with the number of tries and of foreign servers and domains, never their names. One INFO when the settings have stood for ten minutes after that |
| systemd-resolved stops or restarts | No loss and no try. It is known by the processes of its service (`cgroup.procs`), and nothing asks it while it is away: a call over the bus would start it, and so would a connection to its socket since systemd 258. It keeps its links' settings over a restart by itself; where it did not, it is told once |
| Our own resolver does not answer | Nothing is written: the OS is never pointed at a dead resolver |
| Another interface | Never written to. A write behind a loss names the interface by its number, and an interface that took our name without us is somebody else's |
| The daemon stops | A write that is under way gives way, and none starts any more |

#### The limit, and why it is ten minutes

`Pace` in `dns/link.rs` holds it. Nothing tells the daemon that the other program has
ended: while our settings are away, taking them away again leaves no trace. So the only
way to find out is to write, and the longest wait is also how long the names of the
network can stay away after the other program ended.

| Longest wait | Writes against a program that never stops | Names away after it ended |
|---|---|---|
| 1 min | 1,440 a day | up to a minute |
| **10 min** | **about 150 a day**: 9 in the first 17 minutes, then 6 an hour | up to ten minutes |
| 1 h | about 35 a day | up to an hour: read in the lab as 50.8 min |

- **It counts from the last write, not from the loss.** So a loss that comes ten minutes
  or more after a write is written again within seconds, whatever came before it: once a
  day, or every twelve minutes for ever. One that comes every five minutes is written
  again every ten.
- **It never ends.** An end after a day left the settings away until the daemon's next
  start, also when the other program was gone the next morning.
- **A short fight has a short wait behind it**, for the wait is never much longer than
  the fight has lasted.
- Fewer than forty writes in any hour, whatever another program does
  (`neither_the_wait_nor_the_writes_are_without_a_bound`). The one write that
  systemd-resolved gets when it is back with nothing kept is not in it.

⚠️ **An administrator's `resolvectl revert roomler0` is written again too.** Nothing
here tells a person from a program. To keep the settings away, switch MagicDNS or
the exit off, or set `ROOMLERD_DNS_LINK_KEEP=0` for the daemon: it goes on looking,
so the status stays true, and writes nothing again.

While they are gone, `roomler status` says `DNS NOT steered` for the exit, and the
`magicdns` line says `resolver up, OS steer not in effect` with the reason
([its table](magicdns.md#what-roomler-status-says)). That is read as the status is
asked for (`as_they_stand` in `dns.rs`), so it is true before the next look too. The `overlay ip6` line says
`not on the interface` on Linux where the interface does not hold the address,
which is worked out from the IPv4 one. On Windows and macOS nothing looks at either,
and neither line claims it.

## Crash-safety

`process::exit` bypasses Rust's `Drop`, so the paths that hard-exit (watchdog
stall, a fatal goodbye, a duplicate-instance loser, `roomlerd self-update` run
by hand) never run RAII teardown. An auto-update is not one of them: it shuts
the daemon down gracefully (`agents/roomlerd/src/updater.rs:3679`). Three sync,
context-free purges — `overlay::tun::purge_split_default()`,
`overlay::tun::purge_stale_peer_routes()` and `overlay::dns::purge_exit_dns()`
— are folded, with the host ledger's ([below](#exit-client-pins-fr-97-p0e)),
into `roomlerd::purge_exit_routes()` and called:

- at **startup** (a boot-reconciler that heals a stale `/1` *before* the runtime
  reinstalls anything, regardless of `overlay_enabled`), through
  `roomlerd::purge_exit_routes_at_start()`, which waits for the DNS purge for
  10 s at most ([below](#a-start-waits-for-the-dns-purge-10-s-at-most-3291)) and not at
  all for what a Windows router left
  ([below](#a-start-undoes-an-earlier-router-beside-itself-5310)),
- immediately **before every `process::exit`** on the hard-exit paths, and
- (FR-97 P0e) **after every exit of the daemon**, clean ones included, once the
  runtime is dropped (`purge_after_daemon`, `agents/roomlerd/src/app.rs:2668`):
  see [exit-client pins](#exit-client-pins-fr-97-p0e) below.

An exit a replacement follows (the two watchdog exits, and since #5223 an update's,
a rollback's and a requested restart's) waits for the DNS purge 5 s at most and hands
the rest over: [below](#a-stall-exit-hands-a-slow-dns-purge-to-its-replacement-3440).
On Windows the DNS purge starts its `powershell` only where a rule of ours is
stored: [below](#the-dns-purge-looks-before-it-starts-a-powershell-5223).

The stale-route purge drops the peer and subnet routes it finds on the overlay's
TUN, and the end of a generation that logs it tells the two cases apart:

| Line | Logged by | Means |
|---|---|---|
| `overlay: boot reconcile — dropped stale routes left by a previous generation …` | a start (`agents/roomlerd/src/lib.rs:557`) | the process before it never purged them: it crashed, was killed or lost power, or its purge failed |
| `overlay: exit purge — dropped the overlay's routes from its TUN …` | an exit (`agents/roomlerd/src/lib.rs:507`) | routine: an exit drops the routes it leaves, so none black-holes while no daemon runs |

Older agents log the boot line at both ends, so on them an update's own exit
reads like a stale-route find.

On Linux it finds prefix routes only. It lists `ip route show dev <tun>` and
keeps the first fields that carry a length
(`crates/tunnel-core/src/overlay/tun.rs:8169`), and iproute2 prints a host route
without its `/32`. The per-peer routes need no purge there, because the TUN is
not persistent (`persist off`): the kernel removes it, and every route on it,
when its last descriptor closes. So a Linux exit logs the exit line only when
its TUN carries a prefix route, such as a subnet route. On 0.4.204 a TUN with
15 per-peer routes logged nothing, and the same TUN with one prefix added logged
`count=1` (#3533's field read).

Why it matters most on Windows: a Wintun adapter **persists by name** across a
crash, so a leftover `0.0.0.0/1 → roomler` would black-hole all egress to a dead
NIC until the next clean run. On Linux the `dev`-scoped routes auto-cull, but the
boot-reconciler covers kill-9/reboot there too. The NRPT DNS rule likewise
persists across reboot, so `purge_exit_dns()` removes the tagged rule.

### The DNS purge looks before it starts a `powershell` (#5223)

Every start and every exit on Windows ran one to remove a rule that nearly always was
not there. Read on two PCs in use, 0.4.258 on its way to 0.4.259:

| Step | Took |
|---|---|
| a start's purge, before the device goes online | 2.1 s |
| an exit's purge | 2.0 and 2.6 s |
| one more `powershell` for each MagicDNS zone, as the runtime was let go | ended 4.1 to 4.7 s after the clean stop. The runtime's budget is 3 s, so the exit waited all of it, said "a blocking task was left behind", and went on with that program still at work and nobody waiting for it |

```mermaid
flowchart TD
    P["a start's or an exit's DNS purge"] --> R{"a DNS change of ours still running?"}
    R -->|yes| U["not sure"]
    R -->|no| L{"both stores in the registry read whole:<br/>any rule with a comment of ours?"}
    L -->|"something does not read"| U
    L -->|none| N["nothing is started"]
    L -->|"the zones' alone"| Z["one powershell, nobody waits for it:<br/>it is on record for the next start"]
    L -->|"the exit node's catch-all"| C["one powershell, waited for:<br/>10 s by a start, 5 s by an exit with a replacement,<br/>to its end by every other exit"]
    U --> C
```

| Rule | Where | Why |
|---|---|---|
| Ours is a rule with one of two comments: `roomler-exit-dns`, the catch-all, and `roomler-magic-dns`, a zone's | `crates/tunnel-core/src/overlay/dns/ours.rs` (`judge`, `purge_script`) | Another program's rule can be for the same namespace, and stays. A zone's rule written before #5223 has no comment: its own daemon removes it, or the zone's next setup, both by its namespace as before |
| Two stores are read: `HKLM\SYSTEM\CurrentControlSet\Services\Dnscache\Parameters\DnsPolicyConfig`, where the cmdlets write, and the Group Policy's | `dns_probe.rs` (`whole_stores`) | Both are Microsoft's own description of the table ([MS-GPNRPT](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gpnrpt/9f511a7b-8314-49f4-b795-f49e21e20275)). It does not name the comment, so `dns/hosted_rules.rs` reads rules the cmdlets really wrote, on GitHub's own runners alone |
| Any doubt runs the `powershell`, as before | `ours::Left::Unsure` | A store or a rule that does not open, a comment that is not text, a list that ended early, a change of ours still on its way |
| Once a stop has begun no DNS change starts, and a zone's end runs nothing | `dns::note_stopping`, called by `roomlerd::note_stopping` | The exit's one `powershell` removes the zones' rules with the catch-all, and it is the one the exit waits for or hands over |
| A purge that is waited for to its end is on the next start's record too | `dns.rs` (`run_exit_dns_purge`) | The service host ends a worker 8 s after a stop, and the `powershell` lives on: late, it would delete the rule the next start sets |
| So is the program of every other DNS change, for as long as it runs (#5236) | `dns.rs` (`run_change`) | A stop can come while it runs, and then it is the same late `powershell`. The next start itself does not wait. Its own DNS changes do, until that program has ended or is 2 min old (`CHANGE_WAIT`, `Entry::bound`): the names alone, for the overlay comes up beside it. The 2 min are a choice, how long this start's names may go unresolved for such a program, and no measured ceiling: on a guest under full load a purge took 45 s ([#3440](#a-stall-exit-hands-a-slow-dns-purge-to-its-replacement-3440)) and 158.68 s ([#3291](#a-start-waits-for-the-dns-purge-10-s-at-most-3291)), and both ended with the load. They count from the program's own start, so one that never ends costs them once and not at every start |
| Once such a program has ended, the start looks at the stored rules again, and purges what it finds, before its first DNS change (#5236) | `dns.rs` (`adopt_handed_over_purges`, `handoff::see_out`) | The program may have added a rule after the start's own look. Were it the exit node's catch-all, every name of this PC would go to the resolver that the start before had set, until a new steer or purge. A stop in between does not call it off while the process lives; once that has ended, the program is still on the record of the start after. Where the 2 min came first there is no second look: its purge would take out the rules this start has set |
| A stop that finds such a program at work starts one more purge, which waits for it (#5236) | `dns.rs` (`purge_behind_running_changes`), from `dns::note_stopping` | The exit's own look and purge can come before the rule that program adds, and after a plain stop, a removed device or an uninstall no start comes to look again: the exit node's catch-all would name an address that is gone, across reboots. The `powershell` waits by itself, by the program's pid and creation time, until it has ended or is 2 min old. So no exit takes longer, and it lives on where the host ends the worker. It is on the next start's record as every purge, and that start waits for it to its end: as long as for the program itself, and then the time a purge takes. If it cannot be recorded it is ended again. Where no such program runs nothing is started |

An exit ends with one line that names its slow steps: `exit: every step has ended, over
1 s: the runtime 3.0 s, the DNS rules 2.0 s` with the whole time in `elapsed_ms`, or `none
over 1 s` (`runtime_exit::say`, `agents/roomlerd/src/runtime_exit.rs`). What the look found is a line of its own (`say_left` in `dns.rs`), except on a watchdog's exit, which waits on no log line.

### A start waits for the DNS purge 10 s at most (#3291)

On Windows the boot purge of the exit-DNS rule is a `powershell` child (since #5223 only
where [a rule of ours is stored](#the-dns-purge-looks-before-it-starts-a-powershell-5223)), and its
NRPT cmdlets go through WMI. Both run at Normal priority. A host kept busy by
higher-priority work held that child for as long as the load lasted, and nothing
before it could bring the device online: no hello, no remote control, no exec.
A start now waits for the purge 10 s at most. Past that it goes on, and the
purge finishes on a thread of its own.

| A 4-vCPU Windows 11 guest, released 0.4.198, eight spinners at High priority | Unloaded | Under the load |
|---|---|---|
| the purge's `powershell` | 1.70–1.84 s | **158.68 s**, ending 0.3 s after the load |
| `config-backed env fallbacks registered` → `caps probe: cache miss` | under 2 s | 158.75 s |
| `cmd /c exit 0`, from a High-priority parent | 25 ms | 90.6 s |
| `icacls <dir> /setowner`, from a High-priority parent | 14 ms | 18.6 s |

The last two rows say any Normal-priority child waits this way, so the bound
alone does not get such a start to its probe. The next children on that path
were the four `icacls` steps of the config save every start makes for its crash
bookkeeping (`agents/roomlerd/src/app.rs:4948`). A save now reads the
directory's owner and DACL in-process and runs the steps only when they would
change something
([the hardening](operator-systemcontext-smoke.md#3-confirm-the-acl-is-locked-down)).

| The same guest and load, on a signed candidate with both changes | Measured |
|---|---|
| `icacls` children on the start | none |
| the purge's `powershell` | runs to its end within a second of the load's end, in every run; a stale `roomler-exit-dns` rule planted before the start is gone afterwards |
| the purge starts → the bound's warning | **10.28 s** with the worker's console host at High; 40.1 s and 46.0 s with it at Normal, where the warning waits for its own log line (#3438) |
| `config-backed env fallbacks registered` → `caps probe: cache miss` | **19.1 s** with the console host at High; 57.3 s and 57.5 s with it at Normal |

The rig raises the daemon to High. A daemon at Normal shares its console host's
priority, so the console's share mostly belongs to the rig. What still waits on
such a host: the device comes online only when the probe answers, and the
probe's children starve until the load ends (#3439). A worker the watchdog
stopped under the load waited for the exit purge, which had no bound, before its
replacement could start: [the next section](#a-stall-exit-hands-a-slow-dns-purge-to-its-replacement-3440).

```mermaid
sequenceDiagram
    participant S as start (app.rs)
    participant G as PurgeGate
    participant T as thread exit-dns-purge
    participant P as powershell
    participant O as an overlay DNS change
    S->>G: tries_within(10 s): one in flight
    G->>T: spawn
    T->>P: remove the rules tagged roomler-exit-dns
    Note over S: waits 10 s at most
    S->>S: config save, capability probe, hello: online
    O->>G: changes_wait(): a purge is in flight, so not started
    Note over O: the overlay goes on without the steer
    P-->>T: exits, once the load lets it run
    T->>G: none in flight, notify
    G-->>O: changes_go_on(): the loop makes the steer now
```

| Rule | Where | Why |
|---|---|---|
| The start waits for the DNS purge for `START_DNS_PURGE_WAIT`, 10 s | `agents/roomlerd/src/lib.rs:523`, `:544`, called at `agents/roomlerd/src/app.rs:4906` | Unloaded, the purge ends in under 2 s. Only a host that cannot run the child reaches the bound |
| Past the bound the purge still runs to its end | `crates/tunnel-core/src/overlay/dns.rs:1455` (`purge_exit_dns_within`), `:2243` (`tries_within`) | A stale `.`-root rule outlives a crash and a reboot, and it must still go |
| No DNS change begins while a purge is in flight, and nobody waits for it | `crates/tunnel-core/src/overlay/dns.rs:947` (`run_cmd`), `:2305` (`PurgeGate::busy`) | A purge that ended after a steer would delete the steer. The change is `Step::NotStarted` then, the overlay's bring-up and its loop go on, and the purge's end pulls the tick that makes it (`changes_go_on`). A stop ends that, on Windows (#5223): then no change starts any more. Putting it off has no bound on purpose: the steer needs the order, and it is itself a child the same load would hold. Only behind a DNS change of the start before is there one (#5236) |
| A DNS change whose program was not started has not happened (Windows) | `start::Step`, `start::Again` | A zone's or an exit's steer is made by a later tick (`start::Again`). One whose program does not start at all (`Step::CannotStart`) reads as a failure in `roomler status`. An exit's steer that could not be taken out stays `dns_steered`, and a later reconcile takes it out; until then the status of a withheld exit says that DNS still goes to it (`ExitNodeStatus.dns_steer_stays`). What a runtime's end leaves of its own is taken out by a thread that counts as a purge in flight |
| A purge counts in before its thread starts, and out however it ends | `crates/tunnel-core/src/overlay/dns.rs:2201` (`PurgeGate`) | No DNS change slips in between, and a purge that panics holds nothing |
| With no thread to run it on, the purge runs inline and unbounded, with one try | `crates/tunnel-core/src/overlay/dns.rs:2275` | The purge is load-bearing and the bound is not |
| The purge's child has null stdio | `crates/tunnel-core/src/overlay/dns.rs:1407` | A child that outlives its waiter must not hold pipes to it |
| The route purges stay synchronous | `agents/roomlerd/src/lib.rs:544` | They are typed IP Helper calls, with no child to wait for |

What the bound leaves as it was:

- The hard-exit paths and a plain stop still call `purge_exit_routes()`
  synchronously. A process on its way out has nothing to come online for. The
  two watchdog exits are the exception since #3440, and since #5223 every exit
  with a replacement: that one does
  ([below](#a-stall-exit-hands-a-slow-dns-purge-to-its-replacement-3440)).
- The ledger's own purge ran `Remove-NetNat` in line and waited for it, until
  [#5310](#a-start-undoes-an-earlier-router-beside-itself-5310).
- The service's `netsh` for a missing firewall rule, for which a start waits 10 s at
  most ([`overlay-wfp.md`](./overlay-wfp.md#a-busy-computer-one-netsh-at-a-time-5584)), and the
  capability probe's own child, are children the same load holds.

### A stall exit hands a slow DNS purge to its replacement (#3440)

A stalled worker exits so that the supervisor starts a healthy one. Both
watchdog exits ran the exit purge first and waited for it with no bound, so on a
starved Windows host the exit waited for the purge's `powershell` as long as the
load lasted, and the replacement could not start. Measured on 0.4.291 on the
#3291 guest under its load, the daemon and its console raised first:

| Guest time | What |
|---|---|
| 15:32:05.251 | the worker starts the exit purge's `powershell` |
| 15:32:14.672 | the async watchdog logs that its own 5 s sleep took 77 s |
| about 15:32:48 | the load ends |
| 15:32:50.031 | the purge's `powershell` ends |
| 15:32:50.056 | the worker exits with code 2 (`STALL_EXIT_CODE`), 25 ms later |
| 15:32:52.340 | the replacement starts, after its 2 s backoff |

A bound alone would reopen the race the start's bound closed (#3291), across two
processes. The Windows supervisor puts the worker in no job object, so a purge
left running outlives the worker. The replacement's own boot purge is the only
one its gate knew of. If the old purge's `Get-DnsClientNrptRule` then ran after
the replacement steered `.` at an exit, it would delete that steer, which
carries the same `roomler-exit-dns` tag. Killing the old purge would close the
race, but it would throw away its head start on DNS, and nothing would remove
the rule on a host where no daemon comes back. So the exit hands it over:

```mermaid
sequenceDiagram
    participant W as stalled worker (watchdog)
    participant P as powershell (the exit purge)
    participant R as HKLM\SOFTWARE\Roomler\Overlay
    participant S as supervisor
    participant N as replacement (start)
    participant G as its PurgeGate
    W->>P: remove the rules tagged roomler-exit-dns
    Note over W: waits 5 s at most
    W->>R: record ExitDnsPurge, the pid and creation time of P
    W->>S: exit(2), with P still running
    S->>N: start after the backoff
    N->>R: is P running, and created when recorded?
    N->>G: P counts in flight until it ends
    N->>N: its own boot purge, hello: online
    P-->>G: exits, once the load lets it run
    G-->>N: DNS changes go on
```

| Rule | Where | Why |
|---|---|---|
| The two watchdog exits wait for the DNS purge for `EXIT_DNS_PURGE_WAIT`, 5 s | `agents/roomlerd/src/lib.rs:580`, `:615`, called at `agents/roomlerd/src/watchdog.rs:761`, `:854` | Unloaded, the purge ends in under 2 s, so an unloaded exit still finishes it |
| So does a daemon that leaves for an update, a rollback or a requested restart (#5223) | `purge_exit_routes_after_daemon`, `agents/roomlerd/src/lib.rs:632`, by `runtime_exit::leaves` | The package waits for that worker to be gone, and the next one for the service host. A requested restart purged twice, and waited for each slow step twice |
| With the MagicDNS zones' rules alone to remove it does not wait (#5223) | `ours::Left::wait` | Only the overlay's names go to the resolver that is gone, and the next start sets those rules again, behind this purge |
| A purge still running at the bound is recorded and left running, never killed | `crates/tunnel-core/src/overlay/dns.rs:1505` (`purge_exit_dns_before_exit`), `:1728` (`hand_over`) | If nothing comes back on the host, it still removes the rule |
| On Windows a purge starts its program with the file kept open (`spawn_exit_dns_purge`), and a start's makes sure that it ran (`run_a_starts_purge`), its second look too, once an earlier start's DNS change has ended (`purge_what_a_change_left`) | `crates/tunnel-core/src/overlay/dns.rs` | Our program never waits for another program that has a file open (`crates/tunnel-core/src/start.rs`). Every start looks for our rules again |
| If the record cannot be written, the exit waits with no bound, as before | `crates/tunnel-core/src/overlay/dns.rs:1505` | The bound is only safe with the handoff |
| The record lives below `HKLM\SOFTWARE`, beside the host ledger, never in a file | `crates/tunnel-core/src/overlay/dns.rs:1597`, `crates/tunnel-core/src/overlay/host_ledger.rs:509` | Any account may create a file under `%ProgramData%`, and a planted record would hold the SYSTEM daemon's DNS changes for a process of the planter's |
| A start counts every live entry in flight before its own purge | `crates/tunnel-core/src/overlay/dns.rs:1554` (`adopt_handed_over_purges`), called at `agents/roomlerd/src/lib.rs:547` | None of its DNS changes can come before the old purge ends, so the old purge cannot delete a steer the start makes |
| An entry is live only if its pid runs and was created when the entry says | `crates/tunnel-core/src/overlay/dns.rs:1696` (`open_running`) | A pid is reused; an ended process stays openable while a handle to it is held |
| The live entries stay in the record, the newest 16 | `crates/tunnel-core/src/overlay/dns.rs:1554`, `:1599` | A second stall before the first purge ends hands both over |
| `ROOMLERD_EXIT_PURGE_WAIT_S=0` waits with no bound. A watchdog's exit then takes the purge without a bound too, and that one writes a log line | `agents/roomlerd/src/lib.rs:586` | The kill switch |

What it leaves as it was:

- The exits nothing replaces wait for the purge with no bound: a plain stop, a
  fatal goodbye and a duplicate-instance loser. Nothing waits on them, and a
  purge they cut short would have no next start behind it.
- Linux waits as before. A daemon outside systemd (a container, a hand run)
  would leave `resolvectl revert` running beside its replacement's steer, and
  the link config dies with `roomler0` anyway. macOS has nothing to purge.

### IPv4 forwarding on a Windows exit or subnet router (FR-97 P0b-2b)

Windows forwards a packet only when **both** interfaces have
`Forwarding: Enabled`, and every interface ships `Disabled`. So the router turns
it on for the overlay adapter and for the egress adapter of every route it
serves. Until P0b-2b its revert ran `Remove-NetNat` alone, and a device that
stopped serving kept routing between its adapters for as long as it ran
(#2077, defect 2).

```mermaid
flowchart LR
    SETUP["setup: per interface<br/>FWD guid ifIndex before"] --> HOLD["ForwardingHolds<br/>refcount per interface"]
    HOLD --> LEDGER["HKLM\SOFTWARE\Roomler\Overlay<br/>value HostLedger<br/>(GUIDs we turned on)"]
    DROP["Drop: Remove-NetNat,<br/>release each hold"] --> LAST{"last holder, and<br/>it was Disabled?"}
    LAST -- yes --> OFF["Set-NetIPInterface<br/>-Forwarding Disabled"]
    LAST -- no --> KEEP["leave it: another org's<br/>router still needs it,<br/>or it was never ours"]
    CRASH["crash / kill / process::exit"] -.-> PURGE["the ledger is read:<br/>host_ledger::purge() at an exit,<br/>purge_at_start() at a start"] --> OFF
```

| Rule | Where | Why |
|---|---|---|
| The setup script reports each interface's adapter GUID and the forwarding state it **found** | `nat.rs` Windows `setup` | Only what we turned on is ours to turn off |
| Holds are refcounted per interface, and the **first** holder's observation decides | `host_ledger::ForwardingHolds` | Two orgs' routers can share one egress adapter; the second sees `Enabled` because the first enabled it |
| Only GUID identities are recorded | `ForwardingHolds::forwarding_guids` | An ifIndex can name a different interface after a reboot |
| The ledger lives in `HKLM\SOFTWARE`, never a file under `%ProgramData%` | `host_ledger::store` | Any account may create a file in `%ProgramData%`, and SYSTEM acts on the ledger at boot: a planted one would choose the adapter SYSTEM switches forwarding off on. Only SYSTEM and Administrators may write below `HKLM\SOFTWARE` |
| GUIDs are validated strictly before going back into PowerShell | `host_ledger::is_guid` | The ledger is read back at boot |
| `New-NetNat` failures carry WinNAT's own message to the log | `nat.rs` Windows `setup` | `-ErrorAction SilentlyContinue` used to hide why a NAT never appeared (an overlapping Docker/WSL prefix) |
| (P0b-2c) Our adapter comes up **not** forwarding | `tun.rs` Windows `up()`, `winroute::forwarding_enabled_v4` | The boot purge cannot reach it: the adapter goes with the process, and Windows re-applies its forwarding setting when it is created again (field: Enabled after `taskkill /F`) |
| (#5050) The setup script names an interface **before** it turns it on, and the daemon records it as it reads that line; a WinNAT instance is recorded before it is created. Between the two the script looks for its daemon, by pid and start time, and ends if that is gone | `nat.rs` `forwarding_script`, `turn_forwarding_on`, `create_nat` | What a daemon ended in the middle of a setup had turned on was in no ledger, and the next start read `Enabled` as the administrator's own setting. The script outlives the daemon, so it went on to the next interface with nobody to record it |
| (P0b-2c) The ledger records our WinNAT instances; the revert forgets them and the purge removes them | `host_ledger::record_nat` / `forget_nat`, `nat::remove_nat_instances` | A crash left `roomler-overlay` behind (field, 0.4.134 and the P0b-2b candidate alike). Only names like ours are removed (`host_ledger::is_nat_name`), never Docker's or WSL's instance for the same prefix |
| A revert or a purge whose program was not started keeps what it was to undo in the ledger, and one thread of the daemon tries it again (`start::Again`). A WinNAT instance that another router of this daemon relies on stays (`HELD_NAT`) | `nat::undo_what_is_owed`, `try_again_later`, `ForwardingHolds::owe` | What is ours is taken out by us. A setup makes such a try itself and takes the rest over, but never beside one that is at work or did not answer (#5310); a stop's own revert has it all |

> ⚠️ Linux is deliberately unchanged: the revert there leaves `ip_forward` on.
> That sysctl is host-global and routinely shared with Docker and Kubernetes,
> so switching it off on the way out could break them.

> ⚠️ **WinNAT comes with Hyper-V, not with the edition.** The class `setup`
> manages WinNAT through (`MSFT_NetNat`) is registered by the Hyper-V feature.
> Windows Home cannot install it (`Invalid class`); Pro and Enterprise leave it
> off by default (`Not found`). Field, a Windows 11 Enterprise eval VM: absent
> with Hyper-V and Containers off, still absent with Containers on, present
> once Hyper-V was enabled. A device without it withholds the exit and subnet
> offer and says so (`roomler status`, and the admin row). A device that could not ask
> yet, because another program had PowerShell open, says that instead and asks again
> ([above](#retry-and-re-offer)).

### A stop undoes a Windows router first (#5050)

Up to 0.4.256 a stop could leave a router's WinNAT instance and the forwarding on
until the next start's purge. Every step of the revert worked. It came last, and
the service host's 8 s ended before it. Read on a laptop in two orgs, stopped for its
update to 0.4.249:

| Since the stop | What |
|---|---|
| 0.25 s | the clean stop is recorded, and the runtime is let go, for 3 s at most |
| 3.26 s | the budget ends, "a blocking task was left behind": the runtime's own thread, still dropping the overlay's task |
| 3.29 s | the exit's purge drops the overlay's routes. The ledger's purge, behind the exit-DNS purge, never writes its line: the host's 8 s end first |
| 3.74 s | that thread's MagicDNS reverts end, one PowerShell an org. The router's guard is dropped after them |
| 14.2 s and 16.8 s | the new version's purge removes the instance (2.6 s), then switches forwarding off (6.3 s) |

The two reverts alone took longer than a stop has. So the stop starts them itself,
as the first thing it does, in one PowerShell instead of two. It names the adapters
by index: finding one by its GUID there takes `Get-NetAdapter -IncludeHidden`, two
to three seconds on an idle desktop.

```mermaid
sequenceDiagram
    participant H as service host
    participant W as worker (run loop)
    participant R as thread router-stop-revert
    participant P as powershell
    participant L as host ledger
    H->>W: stop event, 8 s to leave
    W->>R: note_stopping(): the gate closes, no setup step starts any more
    par the revert
        R->>R: wait for a setup step on its way
        R->>P: forwarding off, WinNAT out, read both back (a second try if that fails)
        P->>L: nothing of ours is left: clear this run's record
        P-->>R: exit 0: both lists were read, and nothing of ours is in them
        R->>L: forget what went, but for an adapter that was not there
    and the rest of the stop
        W->>W: clean stop, runtime let go (3 s at most), the exit's purges
    end
    W->>R: host_ledger::purge(): wait for the revert, 10 s at most
    alt all of it undone
        W->>L: purge what is still recorded (pins), and clear it
    else something left, or the revert still at work
        W->>L: purge the pins alone, and keep the router's half for the next start
    end
    W-->>H: gone
    Note over P: the host ends the worker, never its children: a started PowerShell ends its work, and clears the record behind it
```

| How the daemon ends | What undoes the router | Bound |
|---|---|---|
| A service stop: `Stop-Service`, the MSI's stop for an upgrade, Windows shutting down | the stop's revert, from the moment the worker hears it | `WORKER_GRACEFUL_STOP_BUDGET`, 8 s (`agents/roomlerd/src/win_service/supervisor.rs:708`), then the worker is terminated. The revert runs beside the rest of the stop and adds no time to it |
| The updater's own exit once it has started the MSI, `roomler restart` | the same | `STOP_REVERT_WAIT`, 10 s (`nat.rs`), once for all of an exit's purges. A setup step whose PowerShell never answers held the exit with no bound otherwise. It comes behind the runtime's 3 s and the exit-DNS purge, 5 s at most since #5223, so the exit ends well before the thread watchdog's 60 to 90 s. A service stop never gets that far: the host's 8 s end the worker first, and the 35 s an installer waits for STOPPED are built on those |
| A fatal goodbye, a duplicate-instance loser, a watchdog exit | the exit's purge, from the ledger | none, as before |
| A crash, a kill, a power loss, a stop that ran out of its 8 s | the next start's purge, from the ledger | the next start |

| Rule | Where | Why |
|---|---|---|
| Every step a router takes on the host, setup or revert, enters the gate, and a stop closes it | `StopGate`, `crates/tunnel-core/src/overlay/nat/stop.rs:34` | An update's stop often finds a worker a few seconds old, in the middle of its setup. That step is waited for and undone, and the next is refused |
| The ledger is cleared only once PowerShell has read both lists back whole; a read that fails is no answer | `stop::undo_script`, `stop::revert` | A provider that does not answer fails the change and the read alike. Read as "nothing left", it dropped the only record, and the next setup took our forwarding for the administrator's |
| The PowerShell clears the record itself, right behind that read | `stop::undo_script`, `stop::Record` | It outlives a worker that is ended at the 8 s, and the clearing was the worker's. Field, 0.4.259 on a Windows 11 lab computer: in two of four stops the host ended up clean and the record did not, and the next start purged a router that was gone. It would also have switched off forwarding an administrator had turned on there since. A record with a pin in it, or with an adapter that is not there, still waits for the next start |
| An adapter with no IPv4 interface is not there, and its entry stays until it is back, in the stop and in a start's purge | `stop::if_index_of`, `ForwardingHolds::keep_away` | One that is unplugged or switched off (a dock's or a USB network card, a VPN's adapter) still has an index, and nothing can be switched off on it. Windows keeps the setting for it, so it may forward again once it is back. Through 0.4.260 its entry was cleared as undone, and the next setup took our forwarding for the administrator's. An entry ends at the first start or stop that finds the adapter there, or with the router that next leaves through it. One whose adapter never comes back stays, the newest 16 of them, and costs a start one typed call each |
| Each record names the run that wrote it, and the PowerShell ends at the first step that finds another run's, or finds its own gone where it stood as the PowerShell began | `HostLedger::run`, `host_ledger::this_run`, `stop::Record` | It can still be at work when the next start sets its router up, and that one records an adapter or an instance before it turns it on. The two records read the same but for the run: the same adapters, an instance of the same name. Before that, the start's purge undoes the old router and then takes its record out; nothing in the stopping daemon takes it out before the PowerShell has ended. A record that does not read holds nothing up |
| What the stop did not undo, or had not yet at the bound, stays recorded, and the exit's purge leaves it alone | `HostLedger::due`, `HostLedger::purged` | That purge clears without reading back. The next start's purge undoes it |
| Only what we turned on goes off, all orgs at once | `ForwardingHolds::release_all` | The process ends, and every org's router with it. While it runs, one org's end still leaves an interface another holds (the refcount above) |
| A router's guard does nothing once a stop has begun | `nat.rs` `Drop` | A second PowerShell there would only hold the runtime's end up |
| Windows only | `nat::note_stopping` | On Linux and macOS the reverts are `iptables`, `pfctl` and `sysctl` calls, which end inside the budget |

An update cuts an exit's clients off no longer than before: the overlay itself ends
0.25 s after the stop, so an earlier revert takes nothing a client still had, and the
new version finds no router in the ledger, where its purge took 9 s before it went online
(since #5310 it goes online first).

> ⚠️ A PowerShell of the stop's that outlives its daemon is not waited for by the next
> start, as an exit-DNS purge is (#3440) and a DNS change (#5236). It gives way instead:
> before each change, and before it clears the record, it looks whose record stands. What
> is left is one step that had already begun when the start's purge took the old record out.

Held by `router_stop_tests` (`agents/roomlerd/src/router_stop_tests.rs`), on
GitHub's own Windows runner alone since it changes the host's network: a worker
that serves a route is stopped and ends at the runtime's budget, or while the
PowerShell is still at work. The host must then be as it was before, for the interfaces
set to forward after a restart too, and the ledger must be empty. The
scripts' own order and answers are held by the tests of `nat/stop.rs`, behind functions
named like the network cmdlets, which change no host.

### A start undoes an earlier router beside itself (#5310)

A router whose end was cut short leaves its WinNAT instance and its forwarding on. The
next start undid them before it went online, in two PowerShells with no bound: 9 s on an
idle PC, 89 s on a busy one, and a PowerShell that never ended would have kept the device
offline for good. Read on GitHub's Windows runner with a WinNAT instance left behind, and
with a `Remove-NetNat` made slow (two runs each, 0.4.271 as published and the change as a
debug build):

| From the daemon's start to its control connection | 0.4.271 | With #5310 |
|---|---|---|
| nothing left behind | 1.7 s, 3.2 s | 0.4 s, 0.5 s |
| the removal takes 60 s | 62.1 s, 62.3 s | 0.4 s, 0.4 s |
| the removal never ends | none in 150 s | 0.9 s, 0.8 s |

The start now takes what is left over as its own record and undoes it on the thread that
already tries such things again. Whoever wants to make a router waits for that, and so
does the first overlay join of a node with routes, for at most 20 s. Nobody else does:
the control connection and remote control are there at once.

```mermaid
sequenceDiagram
    participant S as start (app.rs)
    participant U as thread router-undo
    participant P as powershell
    participant N as overlay runtime
    participant V as server
    S->>S: the ledger is read, and written again as this run's
    S->>U: undo_an_earlier_runs()
    U->>P: forwarding off, WinNAT out, read both back
    S->>V: hello: online
    N->>N: the first join waits, at most 20 s
    alt it ends by itself in that time
        P-->>U: exit 0: nothing of it is left
        U->>U: forget it in the ledger
        U-->>N: way_is_clear()
        N->>V: the first join, with the routes
        N->>N: setup, New-NetNat
    else it ends by itself later
        N->>V: join with no route: "Windows has not removed yet what an earlier router ... left"
        P-->>U: exit 0: nothing of it is left
        U-->>N: way_is_clear(): the retry is due now
        N->>N: probe, setup, New-NetNat
        N->>V: join with the routes
    else 3 minutes are over
        U->>P: end it
        U->>U: WARN with the command that a person can run, then again in 5 s, 10 s, ... 30 min
    else the daemon stops or is killed
        U->>P: end it: the ledger has it for the next start
    end
```

| Rule | Where | Why |
|---|---|---|
| The start waits for no PowerShell of the router's half. The pins and a Mac's pf are still undone in line | `host_ledger::purge_at_start` | A leftover pin can keep the control connection from its server |
| The ledger's entry is this run's from the start on, and an instance goes from it only when Windows has read it back as undone | `nat::owe_an_earlier_runs`, `undo_what_is_owed` | Every later write of the ledger replaces it whole, so one that did not know the entry dropped it. A stop's PowerShell of the run before sees another run's record and gives way |
| No router is set up while such a PowerShell is at work, after one that was ended at its bound, and before one has ended by itself for what an earlier run left. No route is offered meanwhile | `undo::Way`, `nat::gate_offer`, `setup` | The names are the same in every run, so a late `Remove-NetNat` takes out the new instance. A PowerShell that was ended may have left its request with Windows' own service, so only an answer clears the way |
| The first join of a node with routes waits until the undo is over, however it ended, and for 20 s at most. A node that offers nothing, and one with nothing to undo, wait for nothing | `nat::joins_behind_an_undo`, `JOIN_WAITS`, `OverlayRuntime::run` | A client takes a router's subnets in as it installs its connection to it, and up to 0.4.271 never later: one that had let go of the router while it was away took it on at a join without routes, and then had no way to them until its next connection |
| Routes that come after a join without them are said: a WARN, and "routes offered late" in `roomler status`, with the network and what a person does | `offered_late`, `NodeStatus::route_offered_late` | A client that was connected by then may miss them until its connection is made anew, and nothing the router sends changes that. The next start whose first join has the routes says nothing |
| One that ended by itself and did not undo it clears the way too | `undo_what_is_owed` | Nothing can come late then. The setup takes the rest over as before: WinNAT keeps an instance for the same block, and the router's end takes it out |
| One that ended by itself and read both back settles the forwarding, also where the instance stays. The instance alone is tried again | `undo_what_is_owed` | Another program may have turned forwarding on for the same adapter since. Switched off again at each try, its routing would stop every half hour. 0.4.271 switches it off once too |
| Where Windows did not say what is left, the forwarding stays owed for three tries in all. Then it is let go, with a WARN and the command to run by hand | `ForwardingHolds::unanswered` | A provider that does not answer yet, as on a computer that boots, may have switched nothing off, and a computer that is no router any more would forward for good. Asked for ever, it would stop another program's routing |
| It has 3 minutes, and is tried again after 5 s, doubling to 30 min where Windows did not answer or did not do it | `undo::BOUND`, `Tried::waits` | The longest read of a PowerShell of ours on a busy PC is 158.68 s (#3291) |
| It ends with the daemon: a stop ends it within 0.1 s, and a job object does where the daemon is killed | `undo::powershell` | Left behind, it would remove what the next start has made. 0.4.271 left it behind |
| An exit starts no second one while an earlier run's is unanswered | `stop::revert`, `nat::wait_for_stop_revert` | There is no router of this run then, and the next start has the ledger |
| An interface that forwards again right after it was switched off is let go, with a WARN | `stop::FORWARDS_AGAIN` | Another program or an administrator turns it on. Before the read-back it was forgotten without a word |

What stays without a bound, and what each holds: the probe and the setup's own
PowerShells hold the router alone, not the device. At a start, `ip route del` on Linux and
`route`, `netstat`, `pfctl` and `sysctl` on macOS are still waited for in line; #5310
has no read of a slow one.

### The server's addresses follow its name (FR-171)

The server's addresses are taken before the first default route goes in. That list can
be one address of several: a start whose lookup takes long stands on the address its
server answered at before, and the lookup answers later. So the gate takes the list again
at every pass (`reconcile_exit_routing`: every 5 s, and at each change of a carrier),
from the one memory of names that the control connection and `/derp` are dialled by.

```mermaid
flowchart LR
    LOOK["a lookup answers<br/>(ctl_dns)"] --> LIST["the server's addresses<br/>ExitRoutingState::servers"]
    CONN["a connection stands<br/>(control, /derp)"] --> LIST
    LIST -->|"1. a new one, 16 in all"| PIN["add_host_exemption"]
    PIN --> IN{"all of them in?"}
    IN -->|"2. yes"| OUT["one that has left:<br/>del_host_exemption"]
    IN -->|no| GATE{"is it one that the exit<br/>cannot do without?"}
    GATE -->|no| AGAIN["the exit goes on without it,<br/>tried again at the next pass"]
    GATE -->|yes| HOLD["the exit is held back"]
```

| Rule | Where | Why |
|---|---|---|
| A new address goes in first, and one that has left comes out last. While a new one cannot go in, the old ones stay as far as there is room | `reconcile_exit_routing` | A dial can go to any of them at any moment |
| The exit is held back, or taken down, only for an address of the start's list that is still wanted, for one that a connection stands on, and for a relay's. Any other that cannot be pinned is left out, said once for each cause, and tried again at the next pass | `must` in `reconcile_exit_routing` | One more address in a later answer is no reason to send a person's traffic by the uplink in the middle of the exit's use |
| An address that a connection stands on never leaves | `ctl_dns::stands_on`, held by the control loop and the `/derp` loop | Its packets would move into the exit in the middle of the connection, and the exit can be carried by that very connection |
| Any other leaves 30 min after a lookup last named it or a connection last stood on it | `SERVER_ADDRESS_KEPT` | A name server can give another part of a longer list each time, and routes do not come and go with that. A dial to what was known a moment ago is over by then |
| At most 16, also of one answer. In this order: what a connection stands on; what is pinned and still named; new ones, in the order of the answer; what is not named any more, the youngest first. More than 16 only where connections stand on more | `SERVER_ADDRESSES`, `ExitRoutingState::servers_by_rank` | However many addresses a name has, they do not fill the routing table, and a long answer that comes in another order each time moves no route. How many are left out is in the log once |
| ⚠️ An address of a private network, or of the mesh, is not taken from a lookup that was asked while the exit had the default route | `ctl_dns::ThroughExit`, `is_public` in `route_guard.rs` | An organisation's own name server on the exit's side can answer that lookup, and means a machine there. A pin would send this host's traffic for that address to the uplink, where it is not, and the control connection could not come back |
| While no lookup has answered at all, the pass has one asked, behind itself | `ctl_dns::addresses` | Nobody else asks for the name while the connection stands |
| Nothing leaves while nothing is known that could take its place | `follow_servers` | An answer that names nobody is no reason to give up what works |

### Exit-client pins (FR-97 P0e)

A client's carrier-endpoint exemptions (the coordination server, coturn, the
exit's own endpoint) are `/32` and `/128` host routes through the **physical**
uplink. Unlike the `/1`s they do not die with the TUN, and until P0e nothing
recorded which host routes were ours. A tart Mac on 0.4.134 showed that even a
**clean** stop left the server's pin in the table (N13). Harmless on the same
network. After a network change it points at a next hop that no longer answers:
the restarted daemon's control WebSocket cannot reach the server, and the
overlay runtime that would re-pin never starts.

```mermaid
flowchart LR
    ADD["add_host_exemption:<br/>pin in (Linux/Windows: the write<br/>succeeded; macOS: the TABLE shows it)"] --> REC["host_ledger::record_pin<br/>(ip, next hop, interface)"]
    DEL["del_host_exemption"] --> FORGET["host_ledger::forget_pin"]
    REC --> STORE[("ledger<br/>Windows: HKLM\SOFTWARE\Roomler\Overlay<br/>Linux: /var/lib/roomler/<br/>macOS: /var/db/roomler/")]
    FORGET --> STORE
    BOOT["boot, before the overlay"] --> PURGE["host_ledger::purge()"]
    EXIT["every exit of roomlerd run<br/>(after the runtime is dropped)<br/>+ every process::exit path"] --> PURGE
    STORE --> PURGE
    PURGE --> PINS["tun::purge_pins: remove each pin<br/>that STILL matches its record"]
    PURGE --> FWD["nat::restore_forwarding_guids"]
```

| Rule | Where | Why |
|---|---|---|
| A pin is recorded the moment it is in, and forgotten when it is removed | `tun.rs` `add_host_exemption` / `del_host_exemption`, each OS arm | No exit, clean or not, can leave an unrecorded pin |
| One record per address; a re-pin through a new uplink replaces it | `HostLedger::upsert_pin` | The purge must target the route that exists |
| The purge removes a route only while it still matches the record | `tun::purge_pins` | Linux and Windows delete the exact (address, next hop, interface) route. macOS deletes only an unscoped static host route the table shows through the recorded next hop and interface, because `route delete` keys on the destination alone |
| The post-exit purge runs only in a process that passed `run`'s gate (the machine's guard, then the single-instance lock) | `DAEMON_RAN`, set at the end of `start_gate` (`agents/roomlerd/src/app.rs:4480`) | On macOS a second `roomlerd run` returns through `main`; purging there would strip the **running** daemon's routes |
| The Linux and macOS ledgers are believed only from a root-owned directory and file that nobody else may write | `host_ledger::store` (Unix) | Root acts on the ledger at boot |
| Both halves go through one in-process ledger | `host_ledger::LEDGER` | The forwarding records and the pin records never overwrite each other |
| (N12) Every ~3 s the client re-reads each family's uplink, adopts one that moved, and re-pins every pin the table does not show through it | `stale_host_exemptions` (each OS arm), pure decision `tun::stale_pins` | Wi-Fi to Ethernet, or a new network, under an active exit. A pin through the old next hop, or one an interface took with it when it went down, black-holes the endpoint it was pinned for |
| On Windows the uplink is read from a FIB snapshot, not `GetBestRoute2` | `winroute::exemption_view` | The exit's `/1`s out-match any default toward the unspecified address. The snapshot ranks routes as the OS does (longest prefix covering it, then route plus interface metric, connected interfaces only), with our adapters left out |
| A Windows re-pin removes the old route once the new one is in | `add_host_exemption` (Windows) via `host_ledger::pin_record` | Windows keys a route by (interface, prefix, next hop), so the old pin would stay beside the new one and could still win the lookup. Linux's `ip route replace` supersedes it in one step |
| A delete removes the route as it was installed | `del_host_exemption` via `host_ledger::pin_record` | A pin still on an uplink the host has left must come out too |
| (N14) While an exit is active, the network monitor also reads the uplink **beneath** it, and a move there is a Major | `netstate::uplink_beneath_own` via `tun::uplink_beneath`; off: `ROOMLERD_OVERLAY_NETMON_UPLINK=0` | netstate reads "the default" by looking up a far address, and the `/1`s answer that with our own TUN. So a network change under the exit was a Minor, and no control-WS probe or carrier revalidation ran. On the field's Linux client the old WS died with `eth0`, and only the keepalive's second strike found it, 56 s in |
| (N14) Our own exit coming or going is still a Major, but it does not spend the flap cooldown | `netstate::major_demoted`; the delta's `own_capture_only` | The lookup moving onto or off our adapter, with the uplink beneath unchanged and no address lost, moves no socket. As an ordinary Major it opened the 120 s window, and the field's uplink move 13 s later was demoted to Minor, `uplink=eth1` and all. Now a Major like that is damped by any recent Major (so a flapping exit still cannot storm) and opens no window for a real move, so its activation no longer swallows one. Since FR-165 P1 an interface ending off the control path, a container's or a WSL switch's, is damped the same way (`netstate::spends_real_window`) |

N14 in one picture. The pins already followed the uplink (N12); the network
monitor did not, so nothing told the control WebSocket that its socket had gone:

```mermaid
sequenceDiagram
    participant OS as OS routing table
    participant N as netstate
    participant S as signaling (control WS)
    participant O as overlay runtime
    OS-->>N: route / link burst (a NIC down, Wi-Fi to Ethernet)
    N->>N: lookup of a far address → our TUN (the /1s), unchanged
    N->>N: N14 — on our adapter, so also read the /0 beneath it<br/>(Windows FIB view · Linux main table · macOS route -n get default)
    alt the uplink beneath moved
        N-->>S: Major → probe the control WS now (5 s verdict, then reconnect)
        N-->>O: Major → drop stale path evidence, revalidate every carrier
    else nothing moved beneath
        N-->>O: Minor → route wave only
    end
```

⚠️ macOS needs no table walk. `route -n get default` answers with the `/0` itself
while our `/1`s are in, whereas a lookup of a far address answers with a `/1`.
Measured on a tart VM with `/1`s on another interface, 2026-10-14. P1a's uplink
re-read relies on the same behaviour.

AC17 field cells (released 0.4.134, then a P0e candidate; FR-97 §8):

| Cell | 0.4.134 | P0e |
|---|---|---|
| Linux: `eth0` down, default via `eth1` | `active` with **no pins at all** for 75 s, then withheld for good (`Nexthop has invalid gateway`) | re-pinned through `eth1` in **5 s**; `active` throughout |
| Windows: the uplink NIC disabled | withheld for good (`Element not found`), pinning through the adapter it captured at bring-up | re-pinned through the other NIC in **3 s**; `active` throughout |
| `kill -9`, then the uplink moves with the old NIC still up, then a start | Linux: two pins left through `eth0`. Windows: the server's pin left through the old NIC | none left (the boot purge); every pin through the new uplink |
| The control WS across the Linux switch | dead until the keepalive, **56 s** | the same 56 s before N14 |

## Platform support

| Capability | Linux (`overlay-l3`) | Windows (`overlay-l3`) | macOS (`overlay-l3`) |
|---|---|---|---|
| **Client**: v4 egress through an exit | ✓ | ✓ | ✓ (FR-97 P1a) |
| **Client**: v6 egress through an exit (**fail-closed**, with the reason, through an exit that says it serves IPv4 only: [#3562](#the-offer-follows-the-setup-3562)) | ✓ | ✓ | ✓ when the uplink has v6, else **fail-closed** |
| **Client**: `/32`/`/128` exemptions | `ip route replace … [onlink]`, re-pinned when the uplink moves (FR-97 P0e) | IP Helper route via the uplink's gateway, re-pinned when the uplink moves (FR-97 P0e) | `route -n add/change -host`, read back, re-pinned when the uplink moves ([below](#macos-client-fr-97-p1a)) |
| **Client**: DNS steering | `resolvectl … ~.` | NRPT `.`-root rule | a temporary SCDynamicStore catch-all key (FR-97 P1c) |
| **Exit**: v4 egress + NAT | iptables MASQUERADE | WinNAT, which needs the Hyper-V feature; without it (always on Home) the offer is withheld (#2077) | pf, in our own anchor under `com.apple/*` (FR-97 P1b, [below](#macos-exit-fr-97-p1b)); root daemon only |
| **Exit**: v6 egress + NAT | ip6tables MASQUERADE; it says it serves IPv6 only with v6 forwarding on and a v6 uplink (#3562) | ✗: the exit says so (`exit_serves_v6: false`), and its clients keep v6 **fail-closed** | pf NAT66 to a stable global address, where an unscoped v6 default exists; else v6 **fail-closed**, and the exit says so |

A device that cannot serve as an exit advertises nothing and says why, in
`roomler status` and in the admin routes table (FR-97 P0b), rather than
offering a `/0` that every client taking it would black-hole.

### macOS client (FR-97 P1a)

Until 0.4.132 a Mac had no exemption arm at all, and inherited one that
reported every pin as done: the `/1`s then captured the control WebSocket,
coturn and the exit's own endpoint (#2081). 0.4.132 made it refuse, so the exit
was withheld. P1a gives it the real arm:

```mermaid
sequenceDiagram
    autonumber
    participant G as route guard
    participant T as SystemTun (macOS)
    participant K as kernel routes
    Note over T,K: bring-up: route -n get [-inet6] default → next hop + uplink
    G->>T: add_host_exemption(server, coturn, exit endpoint)
    T->>K: route -n get default (re-read: the Mac may have moved)
    T->>K: netstat -rnW -f inet (the TABLE, never a lookup)
    alt our pin, through the uplink
        T-->>G: Ok, nothing written
    else a pin that does not hold
        T->>K: route -n delete -host <ip>, then route -n add -host <ip> <gw>
    else no pin
        T->>K: route -n add -host <ip> <gw>
    end
    T->>K: netstat -rnW -f inet (read back)
    alt unscoped static host route through <gw> on the uplink
        T-->>G: Ok — the gate may install the /1s
    else anything else
        T->>K: delete what is left of it
        T-->>G: Err(the device's cause) — WITHHOLD
    end
    loop every reconcile, at most every 3 s
        G->>T: stale_host_exemptions(pinned)
        T-->>G: pins no longer through the current uplink
        G->>T: re-pin each, or DELETE it, forget it and withhold
    end
```

| Step | Where | What it guards against |
|---|---|---|
| Capture the uplink per family, re-read before every pin | `tun.rs:6335`, `current_uplink` `tun.rs:8994`, `bsd_default_uplink` `tun.rs:379` | A Mac changes networks under a running daemon. A default on our own utun, a route narrower than `/0`, or one with no next-hop address (another VPN's interface route) is never an uplink |
| Read pins from the table, never a lookup | `BsdTableRow` `tun.rs:425`, `bsd_pin_row` `tun.rs:461`, `bsd_pin_holds` `tun.rs:474`, `bsd_table` `tun.rs:8417` | The pin is the **unscoped static** host route for the address (`H`+`S`, never `W` or `I`), flagged `G` through the uplink's next hop. A lookup answers with the scoped clone a connection left instead (below) |
| Look first, then add; replace with delete + add | `add_host_exemption` `tun.rs:7402` | BSD `route` has no idempotent write, and a re-write is a route-monitor event (#1856). `route change` resolves its target the way the lookup does, so it cannot repoint a pin |
| Re-check the pins | `stale_host_exemptions` `tun.rs:7515`, the gate `route_guard.rs:1273` | Wi-Fi ↔ Ethernet, a new network: a `/32` left on the old next hop black-holes the endpoint it was pinned for, the coordination server included |
| A pin that cannot follow is deleted before it is forgotten | `route_guard.rs:1265` | An untracked host route outlives every teardown, and turns into a black hole at the next network change |
| One WARN per cause, and the cause in `roomler status` | `note_exemption_failure` `route_guard.rs:636`, `exemption_withheld_reason` `route_guard.rs:648` | The gate retries every few seconds; 0.4.132 logged the same failure every ~5 s and reported a guess (`no original default route?`) |

> ⚠️ **A lookup does not show a pin.** A destination a connection has used
> keeps an interface-scoped clone of the default route (`WASCLONED,IFSCOPE`).
> The coordination server always has one, held by the control WebSocket. An
> unscoped `route -n get` answers with that clone even after the pin is in.
> Measured on a tart Mac on 0.4.133, before P1a shipped:
>
> | step | `route -n get <server>` | `netstat -rnW -f inet` |
> |---|---|---|
> | before | the clone (`WASCLONED,IFSCOPE`) | — |
> | `route -n add -host` (rc 0) | still the clone | `UGHS en0`, the pin |
> | `route -n change -host … 127.0.0.1` (rc 0) | still the clone | the pin, unchanged |
> | `route -n delete -host` | still the clone | gone |
>
> The first P1a read back by lookup, so it refused every pin for the server
> and left each one in the table untracked. That is why pins are read from
> the table and replaced by delete + add.

> ⚠️ **DNS is not steered on a Mac yet (P1c).** Egress goes through the exit,
> but queries go to whatever resolver the Mac already uses. A LAN resolver is
> on-link, so a `/1` never captures it. `roomler status` says `DNS NOT steered`.

> 🔑 **Kill switch:** `ROOMLERD_EXIT_CLIENT_MACOS=0` refuses every exemption
> again, as 0.4.132 did, so the exit is withheld with that reason. The Linux
> and Windows arms do not read it.

> ⚠️ **Linux and Windows pin through the default captured at bring-up and do
> not re-read it** (`TunIo::stale_host_exemptions` keeps its empty default
> there). On those hosts an uplink change leaves the pins on the old next hop
> until the next restart; FR-97 tracks it.

> **`onlink` gateways (Hetzner + many clouds).** When the host's original
> default route is `onlink` (the gateway isn't in a connected subnet), the
> `/32`/`/128` exemptions must carry `onlink` too, or the kernel rejects them
> with *"Nexthop has invalid gateway"* and the exit stays permanently withheld.
> The agent captures and propagates the flag from the discovered default route
> (fixed after it bit a Hetzner field-test).

### macOS exit (FR-97 P1b)

A Mac serves as an exit node or subnet router through **pf**, the macOS twin of
the iptables arm. Its rules live in our own anchor, one per overlay adapter,
under the stock `com.apple/*` wildcard that `/etc/pf.conf` already evaluates,
so `pf.conf` is never edited (`crates/tunnel-core/src/overlay/pf.rs`).

```mermaid
sequenceDiagram
    autonumber
    participant R as overlay runtime
    participant P as pf.rs
    participant K as pf + sysctl
    participant L as host ledger
    R->>P: probe, before the first join
    P->>K: pfctl -s nat
    K-->>P: nat-anchor "com.apple/*" (the stock ruleset)
    P-->>R: Ok, so /0 and the subnet routes are offered
    R->>P: serve(utunN, the overlay's blocks)
    P->>K: forwarding on (what it was is recorded)
    P->>K: pfctl -a com.apple/roomler-utunN -f - (a nat per egress, pass utunN)
    P->>K: pfctl -E (a pfctl with pid M)
    K-->>P: Token : N
    P->>L: anchor, references (N, M), what forwarding was
    loop every 30 s
        P->>K: re-assert: flushed? pf disabled? our reference freed? forwarding off? interfaces changed?
    end
    R->>P: stop (the guard's Drop)
    P->>K: flush the anchor
    P->>K: pfctl -s References
    K-->>P: N held by pid M? then it is still ours
    P->>K: pfctl -X N (only if so), forwarding back
    P->>L: forget
```

| Step | Why |
|---|---|
| Our own anchor | `/etc/pf.conf` stays untouched: a fresh boot loads the stock ruleset with pf **disabled**, and it references `com.apple/*` |
| `pfctl -E`, then `-X <token>` | a reference token: releasing ours turns pf off only if nothing else holds it. Never `pfctl -d`, which would turn it off under Internet Sharing or a VPN client |
| A reference is ours only by **value and pid** | the kernel derives a token's value from its allocation's address and hands a freed one straight back. After another program's `pfctl -d` freed every reference, its next `pfctl -E` got our old value 20 times out of 20 (FR-97 §8). Released by value alone, our stop would drop **its** reference, and pf with it. So the stop and the boot purge release a token only while `pfctl -s References` lists it with the pid of the `pfctl` that took it; if the list cannot be read, they release nothing, since a reference left held only keeps pf on. The re-assert drops references pf no longer lists as ours and always holds one |
| A `nat` per egress | every `en*` interface with an IPv4 address, plus a default route's interface that is not a tunnel, because Linux's MASQUERADE has no `-o` either. Never another VPN's utun: NAT onto it would hand every peer a path into whatever that VPN reaches |
| v6 | `nat … inet6 … -> <stable global address>`: for `inet6`, `(if)` round-robins over every address of the interface, link-local included. Served only where an unscoped v6 default exists; elsewhere a client's v6 stays fail-closed at the exit |
| Forwarding | `net.inet.ip.forwarding` (and the v6 one) is turned on, and put back as found by the last org guard to stop, unless Internet Sharing is NATing: it needs forwarding too. The re-assert switches it back on if another program switched it off, and the stop then leaves it off, as that program wanted |
| The ledger | a crash skips `Drop`, so the boot purge flushes the anchor, releases the references that are still ours and puts forwarding back |

> 🔑 **Internet Sharing is one more user of pf and forwarding**, and not only
> when someone shares a connection: the same `InternetSharing` daemon is the
> NAT behind vmnet's shared mode, i.e. behind every VM on a Mac in NAT mode.
> Measured on a macOS VM with a vmnet client behind it (FR-97 §8, 2026-10-17):
> - It holds its own pf reference, through `pfd`, and keeps its rules in
>   `com.apple.internet-sharing/*`, so our stop and our purge leave its NAT
>   running.
> - **When its last share stops it switches forwarding OFF**, under a serving
>   exit too. Before the re-assert covered forwarding, a Mac exit stopped
>   forwarding the moment its last NAT-mode VM shut down.
> - The process outlives its last share, by 40 s to a minute here, so
>   "Internet Sharing is NATing" is read from its anchor's `nat` rules, not
>   from `pgrep`.

> ⚠️ **Root only.** `pfctl` needs root, so a per-user daemon's probe refuses
> and the Mac offers nothing, with the reason in `roomler status` and the admin
> routes table (FR-97 P0b). `ROOMLERD_PF_NAT=0` refuses the same way.

> ⚠️ **Still unmeasured:** what the common corporate VPN clients do to pf
> (FR-97 §3.5). The re-assert loop restores our anchor after a `pfctl -F all`,
> pf and our reference after a `-d`, and forwarding after anyone switches it
> off.

> 🔑 **The Application Firewall leaves the exit alone, but stealth mode
> silences its overlay address.** Measured on a Mac exit (FR-97 §8,
> 2026-10-17):
> - Forwarded traffic passed under ALF on, stealth mode, and "block all
>   incoming".
> - With stealth mode on, a ping to the Mac's own overlay address goes
>   unanswered, even from a mesh peer. A failed ping says nothing about a Mac
>   exit's health; check `roomler peers` and the client's egress instead.

### A netstack client (FR-97 P0c-3)

A node in netstack mode (`ROOMLERD_OVERLAY_NETSTACK_SOCKS`, or
`netstack_socks_port` in its config) has no TUN and no routing table: the
mesh lives in a userspace stack inside the daemon, reached through a SOCKS5
front on `127.0.0.1`. Selecting an exit there installs the split-default in
that userspace router only
([`route_guard.rs:1393`](../crates/tunnel-core/src/overlay/runtime/route_guard.rs#L1393)),
so the exit carries exactly what the front dials and nothing else.

```mermaid
flowchart LR
    S["a SOCKS5 client<br/>curl --socks5 127.0.0.1:1080"] --> F["SOCKS5 front"]
    F -->|"IPv4 address"| U["userspace stack<br/>+ router: the exit's /1s"]
    U --> W["WireGuard"] --> E["exit: NAT → internet"]
    F -.->|"IPv6 address, or a name<br/>that is no overlay peer"| X["refused<br/>(host unreachable)"]
    A["every other app"] --> O["the OS: no overlay route"] --> L["the local uplink, directly"]
```

| What | Through the exit? | Why |
|---|---|---|
| A SOCKS5 connect to an IPv4 address | ✅ | the front dials it as given ([`netstack_socks.rs:76`](../crates/tunnel-core/src/overlay/netstack_socks.rs#L76)) |
| A name the SOCKS client resolves itself (`curl --socks5`) | ✅ | it reaches the front as an IPv4 address |
| A name handed to the front (`curl --socks5-hostname`) | ❌ refused | the front resolves names only to overlay peers |
| An IPv6 address | ❌ refused | the front takes no IPv6 destination that is not an overlay address |
| Any app not using the front | ❌ direct | nothing in the OS routes through the overlay |
| DNS | never steered | below |

`roomler status` says so, from `ExitNodeStatus.socks5_port`
([`lib.rs:122`](../crates/localapi/src/lib.rs#L122)):

```text
  exit node   <exit> (active for SOCKS5 clients of 127.0.0.1:1080 only — IPv4 destinations; nothing else on this host uses it)
```

Before P0c-3 it printed `active, v6 on, DNS NOT steered`, as if every app on
the host left through the exit (field, 2026-10-17; FR-97 §8).

⚠️ **A netstack node never steers the host's DNS**
([`dns_steer_allowed`](../crates/tunnel-core/src/overlay/runtime/route_guard.rs#L560)).
The steer is host-wide on Windows (an NRPT catch-all) and macOS (a resolver
entry). On a node whose OS routes nothing through the exit it would only move
every app to the public upstream over the uplink, and on a managed laptop cut
it off from its internal names.

⚠️ **A netstack node never serves as an exit or a subnet router.** Its stack
terminates every packet addressed to it and forwards none, so it withholds
every route offer, whatever the host's own NAT could do: the reason is
`this node runs the userspace netstack, which forwards nothing for its peers`,
in `roomler status` and in the admin routes table. Before P0c-3, a netstack
node on a host where iptables worked offered `/0` (field, 0.4.141), and every
client of it would have black-holed.

## Caveats & gotchas

- **An exit reroutes the client's *inbound*-connection replies too.** If you
  manage the client host over SSH from an un-exempted external IP, activating an
  exit will **break your own session** (the reply routes out via the exit →
  asymmetric/rp_filter-dropped). Manage the host over an *exempted* path (the
  coordination server / a relay IP), or pre-pin your management source as a
  `/32` exemption, before enabling exit routing. Do **not** enable exit routing
  on a host you can only reach over its default route.
- **Windows exits are v4-only** (no WinNAT v6): clients get v4 egress and v6
  fail-closed. Since #3562 the exit says so in its join, and its clients say
  why (`v6 fail-closed: the exit serves IPv4 only`); until then they said
  `v6 on` while the exit dropped their v6.
- **An exit whose setup failed offers nothing, and tries again** (#3562). The
  log says `route offer WITHDRAWN` with the failing step, and the retries back
  off to one per 30 min. `ROOMLERD_ROUTE_OFFER_UNPROBED=1` keeps the offer as
  it was before, partial setup and all.
- **A re-install of the exit peer used to black-hole v4 egress** (fixed in
  FR-97). The reconcile writes the split-default `/1`s into the exit peer's
  WireGuard allowed-IPs once; a later re-install of that peer (a carrier
  rebuilt, a netmap update) runs the generic `install_subnets`, which
  *replaces* its allowed-IPs with its real subnets. The `/1`s were gone while
  `split_default_installed` still read true, so the OS `/1`s kept routing
  into the TUN and every packet found no peer, with `roomler status` still
  saying `active`, until a restart. The signature in the log is
  `dropped advertised default route(s) … peer=<the exit>` right before egress
  dies. The reconcile now re-asserts the split-default every time it finds it
  missing (`route_guard::split_default_missing`), as it always did for the v6
  half (`set_v6_exit`), and says so in a WARN.
- **The daemon's own name lookups follow the exit's DNS steer too, so they
  must never WAIT on it** ([#2187](https://github.com/gjovanov/roomler-ai/issues/2187)).
  When an exit's DNS stops answering while its carrier stays up, nothing tears
  the exit down. Every lookup through it waits out the OS resolver's whole retry
  schedule (~11 s a query on Windows), and two things broke:
  - The carrier plane resolves its STUN names on the overlay loop, so a network
    change stalled the loop for 48 s (`handler ran long …
    stage="rebuild_direct_plane" ms=48176`, then `no resolvable STUN server`).
  - Worse, a control WS that dropped for any reason could not reconnect at all.
    `connect_async` resolved the server through the same dead exit on every
    attempt. Since rc.307 the overlay runtime, its exit and its DNS steer survive
    a WS drop.

  The daemon's own names (the server behind the control WS and DERP, the
  exemption pins, the STUN/TURN hosts) now go through one memory,
  `tunnel_core::ctl_dns`:

  | Name | What a caller gets |
  |---|---|
  | resolved within its TTL (5 min) | the answer; no lookup at all (FR-48's socket growth stays fixed) |
  | resolved before, TTL past | the last good answer **at once**, and one refresh behind the caller |
  | refresh failed | the last good answer; the next lookup a minute later, where the newest one failed |
  | never resolved | waits for its first lookup, at most 5 s. A dial then asks anew, for as long as the dial itself lasts, and what it hears is remembered |
  | never resolved, and a control connection stands at the address its server answered at before (FR-171) | that address **at once**, and a lookup behind the caller. Any lookup's answer replaces it |

  The control WS and DERP dial the remembered address with the URL itself
  (`roomlerd::ws_connect`), so TLS still checks the server's name. When every
  remembered address fails, the answer is distrusted and looked up again.
  Every one of these names is known before any steer exists (the control WS
  connects before the overlay comes up), so this is a memory rather than a
  second resolver: the lookups still go through the steer, but no caller waits
  on them. Each of these lookups runs on a thread of its own, so the daemon's stop
  does not wait for it (#5364), nor for that of a dial by a name that nothing has
  resolved yet (#5385).
- **At a start the address of before stands in for a lookup that takes long** (FR-171).
  The system's name service answers a lookup, and on a Windows computer whose processors
  are all taken it gets no turn, so a restarted daemon was ready and did not know where
  to dial. The daemon keeps where its control connection stood in
  `server-addresses.json`, beside `config.toml`, and a start uses it:

  ```mermaid
  sequenceDiagram
      participant D as the daemon's start
      participant L as the lookup
      participant S as the server
      D->>L: where is the server's name?
      alt it answers within 2 s
          L-->>D: an address
          D->>S: dials it, and the file is not used
      else nothing after 2 s
          D->>S: dials the address of before, beside the lookup
          S-->>D: proves its name (TLS) and opens the websocket
          Note over D: this address is now what everybody<br/>here gets for the name
          L-->>D: an answer at last, and it replaces that address
      end
  ```

  - What stands first is the connection. When the lookup answers first, its address is
    dialled as ever, so a server that has moved costs what it cost.
  - Only a connection that stands counts. A machine at the old address that cannot prove
    the server's name is told nothing, and a refusal from there is not the server's word.
  - Only for a server that is reached over TLS and by a name. `ws://` and an address
    literal go as before.
  - Kept are the last four addresses of a server, the last one first, for eight servers.
    Each is dialled once in every dial, beside the lookup, for as long as no lookup has
    answered. A dial that fails there counts for the loop's pauses like any other. The
    file is a hint: one that is missing, damaged, too large or of a later version is no
    answer and no error.
  - `/derp` to the same host and port goes to the same address, for it asks the same
    memory. The names of STUN and TURN servers are not kept: at a start each one's first
    lookup can hold the mesh for up to 5 s, as before.
  - What an exit node's default route leaves out is asked for by the host and port of
    `ws_url` (and of `server_url`, where that is another one), so the list has the
    address the connection stands on. Before, it was asked for by port 443.
  - The log says `dialling the address it was reached at before` and `connected at the
    address of before`.
- **A lookup can last for ever, and the next one must not wait for it** (#5385). On
  Linux nothing ends a `getaddrinfo` whose question a server took over TCP and never
  answered. Every later caller used to join that one lookup, so a device whose server
  had moved meanwhile dialled the old address until it was restarted. Now a caller
  joins a lookup of at most 5 s, and after that a new one is asked beside it
  (`ctl_dns::fresh_after`):

  | Lookups out, of all the names that are dialled | A new question about one of them waits at most |
  |---|---|
  | fewer than 32 | 5 s |
  | fewer than 96 | 5 min |
  | fewer than 256 | 30 min |
  | more | a quarter of the time since the name's oldest one was asked |

  - It never waits longer than that quarter, and never less than 5 s. The names that
    nothing dials (STUN, TURN) have the quarter alone.
  - **A sign that the resolver answers makes the next question due at once** (#5522),
    also where the table would have it wait for minutes. A sign is another network, or
    an answer to any other name (`due_by_sign` in `crates/os-lookup`). It has one new
    lookup of a name asked, never within 5 s of the last one, and each such lookup that
    does not end either doubles that time. So a network that comes and goes all day
    leaves at most 14 more lookups of a name behind, and 22 in a year. The table does
    not count them.
  - The table is for lookups that never end. A resolver that is only silent ends each
    one after its own 10 to 30 s, and a name has at most six out.
  - The newest answer counts. An older lookup that ends late never replaces it, and it
    still helps where nothing newer has answered.
  - Each one left behind holds a thread and a socket. With 258 of them a daemon had 283
    open files instead of 24, 273 threads instead of 16, and 8 MB more memory. The 256
    are a quarter of the 1024 open files that systemd lets a service start with.
  - Windows and macOS end every lookup themselves, because there another process asks
    the question. Windows' DNS Client service ends one after 10 to 12 s, and macOS's
    mDNSResponder after 30 s, both for a silent server and for one that holds the
    question over TCP. So a name has at most two lookups out on Windows and six on
    macOS, and the larger numbers of the table are Linux's alone. macOS lets a daemon
    that launchd starts have 256 open files, and a lookup there is one of them.
  - macOS asks nothing more about a name while a server keeps the connection open that
    it took the question on, also when that server answers everything else. The daemon
    is back when the server closes that connection, or when the Mac gets another
    resolver, as on a new network. That was so before #5385 too.
  - The cells in `crates/tunnel-core/src/ctl_dns/os_resolver_tests.rs` print these
    times on both systems.
- **No other name that the daemon looks up holds a stop either** (#5385), except
  WebRTC's. Each one is asked of the OS as before, with the same answer in the same
  order, but on a thread of its own (`crates/os-lookup`). A stop waited 3 s for one that
  was out. What never ends has a bound for each kind of name:

  | The name | Asked with | What is left behind at most |
  |---|---|---|
  | the daemon's own: its HTTP requests, the check before the first dial, a relay over UDP or TLS, the probe of a region | `lookup_own` | the first eight of a name at once, then a new one beside the others after a quarter of the time without an answer: about 70 a name in a year, and at most 22 more by signs |
  | somebody else's: the target of a forward, a browser's `.local` name | `lookup_given` | 512 for all such names together, as many as the runtime's pool has threads |
  | the target of an SSH forward | `on_its_own_thread` | the ceiling on forwards |

  - With 512 of the second kind that never end, a new forward by name fails at its own
    limit until the daemon is restarted. Forwards to an address go on, and so does
    everything of the daemon's own. Before, the whole pool was gone then.
  - **WebRTC asks for its STUN and TURN names on the pool still**: that call is in a
    crate of others. It holds a stop for 3 s, and only in the first 10 s or so of a
    session whose resolver is silent. With lookups that never end a session leaves up to
    17 of the pool's threads, so about 30 such sessions fill it. A `webrtc-dc-v1` tunnel
    asks at both of its ends
    ([tunnels.md](tunnels.md#an-exit-gathers-with-its-sessions-ice-servers-5578)).
  - `lookup_gate` in `crates/agent-core` reads the daemon's source and fails on a new
    lookup on the pool.
- **Consent** is currently auto-granted on the agent (see the remote-control
  known issues); an exit node forwards for any approved client in its tenant.
- **Approval reaches clients at once; the OFFER needs a re-join.** The approve
  and exit-node toggles re-fan the node to its peers immediately
  (`crates/modules/network/src/routes/overlay_route.rs:356`, `:433`, through
  `overlay::refan_node`, `crates/modules/network/src/overlay.rs:1768`), so no
  client re-joins. What does is the exit node itself: the server refuses to
  approve `/0` on a node that has not advertised it, so set
  `overlay_exit_node_enabled` in its config and let it re-join first.

## Verifying it works

From the client, after `roomler status` shows `exit node <name> (active, v6 on,
DNS steered)`:

```bash
curl -4 https://1.1.1.1/cdn-cgi/trace | grep ^ip=    # → the EXIT's public v4
curl -6 'https://[2606:4700:4700::1111]/cdn-cgi/trace' | grep ^ip=   # → EXIT v6
# No DNS leak: on the client's PHYSICAL iface there should be NO outbound :53
sudo tcpdump -ni <phys-iface> port 53          # → silent while the exit is up
```

(Use IP-literal targets like `1.1.1.1` for the egress check so it doesn't
depend on DNS.)

## Turning it off

- **Per client:** remove `overlay_exit_node` from `config.toml` and restart the
  agent (clean teardown reverts routes + DNS). On a Mac,
  `ROOMLERD_EXIT_CLIENT_MACOS=0` withholds the exit without touching the config.
- **Stop offering:** set `overlay_exit_node_enabled = false` on the exit; the
  admin can also un-approve via `PUT …/exit-node { "enabled": false }` (clears
  `/0` from `approved_routes`).
- **Whole feature:** it's `overlay-l3`, default-OFF — a build without the
  feature, or `overlay_enabled = false`, has no exit paths at all.
