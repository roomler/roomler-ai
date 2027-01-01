# Overlay NAT-traversal cascade

> Cross-ref: the L3 overlay mesh is part of the remote-control / tunnel
> subsystem ([`docs/remote-control.md`](./remote-control.md)). This doc covers
> how two overlay nodes pick a WireGuard **carrier** — and, in particular, how
> a NAT'd node reaches another without a relay hop. The Windows-firewall piece
> is [`docs/overlay-wfp.md`](./overlay-wfp.md); the exit-node routing on top of
> a carrier is [`docs/overlay-exit-nodes.md`](./overlay-exit-nodes.md).
>
> For the **end-to-end picture with diagrams** — control plane vs data plane,
> every tier as a sequence diagram, and which one wins inside vs outside a
> corporate VPN — see
> [`docs/overlay-communication.md`](./overlay-communication.md).

## The carrier cascade

Every overlay peer link rides one **carrier** — the transport the WireGuard
datagrams travel over. The runtime picks the best one available, in priority
order, and demotes to the next tier if it can't establish:

| Tier | Carrier | When it wins | Flag (default) |
|---|---|---|---|
| LAN direct | UDP on the shared interface socket | peer is on one of our LANs (the same /24, or our own prefix down to /16) | `ROOMLERD_OVERLAY_DIRECT` (**on**) |
| **A** direct-to-public | UDP via an unbound egress socket | peer's NIC holds a public IP | `ROOMLERD_OVERLAY_PUBLIC_DIRECT` (**off**) |
| **C** srflx hole-punch | UDP via the **punch socket** | both ends NAT'd (not both symmetric) | `ROOMLERD_OVERLAY_SRFLX` (**on** since rc.200) |
| **D** single-relay | ONE coturn allocation + a raw dialer, QUIC-over-TURN | nothing direct works **and ≥1 side is UDP-capable** | `ROOMLERD_OVERLAY_RELAY_SINGLE` (**on** since rc.200) |
| **D″** DERP | `/derp` WSS on `roomler.ai:443`, pubkey-addressed, raw WG | **both** ends UDP-blocked (TCP-only net) | `ROOMLERD_OVERLAY_DERP` (**on** since rc.203) |
| **D‴** org relay | a tenant-owned `roomlerd` forwarding Geneve-framed WG ciphertext on UDP 3478 (FR-19) | the server **minted a session** for the pair (org switch, ACL grant per member, an approved + serving relay) — a relay *kind* beside TURN/DERP, not a new tier | `ROOMLERD_OVERLAY_ORG_RELAY` (**off**) |
| **D′** both-allocate relay | two coturn allocations (raw / QUIC) | single-relay off, or a mixed-capability pair | always available (fall-through) |

LAN direct and the relay predate this work (rc.131–rc.135; the relay is the
original path). **Phases A / C / D** are the NAT-traversal cascade. **C (srflx
punch) and D (single-relay) shipped default-ON in agent rc.200** after being
field-proven in a buildhost↔fleet-host-2 netns NAT lab (cone↔cone → direct punch 0% loss
~0.6 ms; sym↔sym → single-relay 0% loss ~1.3 ms). A is still default-OFF
(public-on-NIC is rare and its own field arc). Each gate takes
`0`/`false`/`no`/`off` to disable. Single-relay needs the QUIC carrier
(`ReadyLink.single_relay` forces it): a raw relay carrier discards the recv
source, so an anchor can't reply to a symmetric dialer's coturn-observed port —
only quinn's server consumes it.

The relay always works but is the worst option: it adds a hop's latency, a
coturn dependency (dies on UDP-blocked / TLS-inspecting corp nets), and — for
the exit-node feature — a cross-NAT **hairpin** that never carried in the field.
Getting off the relay is the whole point.

```mermaid
flowchart TB
    START["peer appears in netmap"] --> LAN{"on one of<br/>our LANs?"}
    LAN -->|yes| LOK["LAN direct<br/>(interface socket)"]
    LAN -->|no| PUB{"peer NIC holds<br/>a public IP?<br/>(flag: off)"}
    PUB -->|yes| POK["direct-to-public<br/>(unbound egress socket)"]
    PUB -->|no| SRFLX{"both NAT'd,<br/>not both symmetric?"}
    SRFLX -->|yes| CPUNCH["srflx hole-punch<br/>(the punch socket)"]
    SRFLX -->|"both symmetric"| REL{"≥1 side<br/>UDP-capable?"}
    CPUNCH -->|"punch fails"| REL
    REL -->|yes| SINGLE["single-relay:<br/>ONE coturn allocation,<br/>QUIC-over-TURN"]
    REL -->|"both UDP-blocked"| DERP["DERP: /derp WSS :443,<br/>pubkey-addressed raw WG"]
    SINGLE -.->|fallback| BOTH["both-allocate relay"]
    LOK & POK & CPUNCH -->|"established"| MBB["stay; upgrade probes may<br/>promote a better tier later<br/>(make-before-break)"]
```

## What each direct tier needs

- **LAN direct** — the peer advertised an `ip:port` on one of our LANs.
  Reliable L2, no NAT games. One socket per interface (bound to the interface
  IP + `IP_UNICAST_IF`-pinned on Windows) so a full-tunnel VPN can't steal the
  egress. What counts as our LAN is the next section.
- **Phase A (direct-to-public)** — the peer's NIC holds a **public** IP (bare
  metal / Hetzner, not 1:1-NAT). A NAT'd client dials it directly; WireGuard
  endpoint-roaming + the exit-side *accept* path (below) complete the handshake.
  No STUN needed — the public side has no NAT filter to open.
- **Phase C (srflx hole-punch)** — **both** ends are NAT'd. Each learns its own
  public mapping via STUN (server-reflexive = "srflx"), advertises it, and the
  two dial each other simultaneously so both NATs' filters open. This is the
  classic UDP hole-punch, described in detail below.
- **Phase D (relay)** — last resort; see "Relay" below.

### Which of its addresses a device tells its peers

The IPv4 addresses on its real network cards: `lan_card_denied` in
`crates/tunnel-core/src/overlay/direct.rs`. An address on a virtual one (a switch, a
VPN, a container's bridge) is one that no other computer can reach. A device without
any such address has no direct LAN path and binds no direct socket.

- **By words** in the interface's name and, on Windows, in the driver's name for it.
- **On Windows also by what Windows says itself**: an adapter that it does not call
  hardware is left out, whatever its name.

**A Windows guest's own card is a real one**, although two makers name it with a
word from that list. It counts if Windows calls it hardware:

| Card | Its driver's name | Hardware | Told |
|---|---|---|---|
| a guest's, on Hyper-V and Azure | `Microsoft Hyper-V Network Adapter` | yes | yes |
| a part of the host's card that is handed to the guest (SR-IOV; older Amazon instance types) | `Intel(R) 82599 Virtual Function` | yes | yes |
| a host's switch that only its guests reach: WSL, Default Switch, Docker, one its owner made "internal" | `Hyper-V Virtual Ethernet Adapter` | no | no |
| a host's switch that is bound to its network card ("external") | the same | no | yes |

**On a host with an external switch Windows moves the host's own address from the card
to that switch**, so that one is its LAN address (#5550). Names and the hardware bit do
not tell the two kinds of switch apart. Windows' own table of what stands on what does
(`GetIfStackTable`, `stands_on_a_card`):

```mermaid
flowchart LR
    subgraph external
      A["vEthernet (LAN)<br/>the host's address"] --> B["its switch"] --> C["the network card"]
    end
    subgraph internal
      D["vEthernet (WSL)"] --> E["its switch"]
    end
```

- It is read for an adapter of Hyper-V only. A VPN's adapter, a team or a bridge that
  Windows does not call hardware stays out, whatever it stands on.
- A second adapter of the host on an external switch is on the LAN too, and is told if it
  has an address.
- `ROOMLERD_OVERLAY_LAN_IFACE_FILTER=0` leaves nothing out.

### Which peer counts as on our LAN

A device sends its peers its LAN addresses without their prefix, so each end
decides alone, from its own interfaces
(`resolve_direct_candidates` in `crates/tunnel-core/src/overlay/runtime/establish.rs`):

1. **The same /24** as one of our addresses. It needs no prefix, and holds where
   ours is narrower too (a cloud network's `/32`).
2. If no address of the peer's passes that: **inside the prefix of one of our
   interfaces, when that is /16 to /23** (#5150). An office on a /22 is one LAN,
   and a neighbour's third octet differs. A wider mask (a carrier's or a VPN
   client's `/8`, a classful one typed by hand) says nothing about the segment, and
   an unknown one neither: there rule 1 stands alone.

Both are guesses. The same private range is in use at many sites, and a hotel's
/16 isolates its guests. So the LAN is dialed as a probe beside the carrier in use,
and a wrong guess ends at the probe's 12 s deadline.

**A wrong guess is probed again about every 75 s, for as long as the pair is on a
relay.** With make-before-break on, a failed LAN probe never earns a longer pause
(`suppression_half_life` in `crates/tunnel-core/src/overlay/path.rs`). In a
simulated hour that was 48 probes, and they held the pair's one probe slot for 720 s,
a fifth of the time. The path prober also pings the guessed address every 5 s, as it
does every candidate. The relay carries the pair throughout, and the punch gets its
turns between the probes.

Rule 2 is wrong more often, and is kept cheaper:

- It never holds the srflx punch back. For a pair behind one public address rule 1
  does, until the LAN has failed three times.
- It is off with make-before-break off (`ROOMLERD_OVERLAY_MBB=0`), where an upgrade
  takes the relay down before the LAN has answered.

Two more networks where rule 2 guesses wrong: a carrier that hands its customers a
/16 to /23, and a VPN whose pool is one. Most VPN adapters are not among the
interfaces the LAN tier uses, but it knows them by name and does not know them all.

Nothing a device advertises depends on this.

### When the LAN tier is gated: a VPN capture, or a dead own route

FR-33 gates the LAN tier off when a packet to a LAN neighbour would leave
through another interface. That is a corporate VPN's split-prefix capture
(`crates/tunnel-core/src/overlay/path.rs:900`). Routing around a capture is
VPN policy evasion, so the gate only reports it. The fix belongs in the VPN
profile.

The same lookup also fires when the interface's **own** prefix route is broken
underneath it. On CORPLAP-3 (2026-10-10), AnyConnect in split-exclude listed
the home LAN `192.168.8.0/24` as non-secured, yet the Wi-Fi's own on-link row
carried next hop `192.168.0.1`, a gateway from a network the laptop had left.
ARP left it `Incomplete`. Windows skipped the row, a LAN packet fell through to
the VPN's `0.0.0.0/0`, FR-33 read "captured", and the pair relayed. An on-link
ping answered in 1 ms. AnyConnect's own "Routing table - Original" snapshot
already held the stale row, so a VPN reconnect does not cure it.

That case is repaired, not reported
(`crates/tunnel-core/src/overlay/lan_repair.rs:165`, run from the network-state
sample before the capture probe at `netstate.rs:1163`):

```mermaid
flowchart TD
    A["LAN address on interface I, prefix P"] --> B{"I's own row for P:<br/>next hop set and outside P?"}
    B -- "no (on-link, or missing)" --> N["nothing to repair<br/>(FR-33 reports any capture)"]
    B -- "yes: dead row" --> C{"another interface routes P<br/>or anything inside it?"}
    C -- yes --> X["a capture: stand aside<br/>(remove our halves)"]
    C -- no --> D{"the dead next hop belongs to another interface?<br/>(its row's next hop, or inside its subnet)"}
    D -- yes --> X
    D -- no --> R["install P on-link as two halves (plen+1)<br/>on I, metric 0; the dead row is left as it is"]
```

| Check | Why |
|---|---|
| Next hop outside the prefix | A next hop has to be on-link, so this row can never carry a packet. |
| No other interface routes the prefix (`lan_repair.rs:154`) | A VPN captures a LAN with rows of its own (Check Point's two `/25`s via its adapter). Then this is a capture, never ours to route around. |
| The dead next hop belongs to no other interface (`lan_repair.rs:142`) | A LAN row pointed *into* a tunnel (its gateway, its subnet) is how a VPN could block a LAN it does not exclude. A stale gateway belongs to nobody. |
| Two halves, not a replacement | They outrank the dead row by length, and nobody's row is deleted or edited. |
| Stateless | Every sample re-derives the verdict from the table. Halves are removed when the row heals, the interface moves to another network, a capture appears, or the switch is off. A restart leaves nothing orphaned. |

> ⚠️ The repair never lifts a real capture. When a capture is real, the VPN's
> filter drops the LAN traffic too (FR-33 pktmon, 2026-09-03), so nothing could
> pass anyway, and pretending otherwise would bring back FR-33's futile probes.

Switch: `ROOMLERD_OVERLAY_LAN_ROUTE_REPAIR` / config `overlay_lan_route_repair`
(Windows; default on; off removes the halves). Each install is one WARN line
naming the prefix, the interface and the dead next hop.

### Remote desktop is not on this cascade by default

This cascade carries the overlay. A remote-desktop session is WebRTC with its
own ICE, and unless the device allows it, that ICE stays off the overlay:
`AccessPolicy.rc_overlay` is off by default, so the overlay's blocks and the
derived-v6 ULA are kept out of a session's host candidates, remote candidates
and ICE servers (`agents/roomlerd/src/rc_overlay.rs`, FR-64, #1882). With `on`,
or `auto` when the session decides so (FR-128), a pair over the overlay is
carried by whichever tier this page picked, and the session has no view of
that tier. The rule, and its one gap (#3359), are in
[remote-control.md §4.4](remote-control.md#44-whether-a-session-may-ride-the-overlay-1882).

## Phase C: the hole-punch, precisely

Two facts about this codebase's WireGuard make the punch simpler than a generic
ICE agent:

1. **WG *is* the punch burst.** A direct carrier initiates bilaterally
   (`install_ready` / `add_direct_peer` with `initiate=true`), and boringtun
   retransmits the handshake INIT every ~5 s for ~90 s. So both ends are already
   firing INITs at each other on a tight cadence — no separate "punch packet".
2. **The netmap fan-out *is* the rendezvous.** When a node trickles its srflx
   (`rc:overlay.srflx`), the server fans a netmap delta to every peer within
   WS-delivery skew (~sub-second). NAT mappings/filters live ≥30 s, so the two
   ends don't need a shared clock — first attempts are naturally near-
   synchronous, and the periodic re-upgrade tick (below) closes any larger skew.

So Phase C is **not** a rendezvous protocol. In sequence form:

```mermaid
sequenceDiagram
    participant A as Node A (behind NAT-A)
    participant S as Server (netmap fan-out)
    participant B as Node B (behind NAT-B)

    A->>S: rc:overlay.srflx {ip:port seen by STUN, from the punch socket}
    B->>S: rc:overlay.srflx {…}
    S-->>A: netmap_delta: B's srflx endpoint
    S-->>B: netmap_delta: A's srflx endpoint
    par both dial from their punch socket
        A->>B: WG handshake INITs (retransmit ~5 s for ~90 s)
        B->>A: WG handshake INITs
    end
    Note over A,B: first packets open each NAT's outbound mapping —<br/>crossing INITs complete the punch (WG itself IS the punch burst)
    A-->>B: direct carrier established (srflx tier)
```

It's five concrete pieces:

### 1. Dial from the socket that owns the advertised srflx ("the punch socket")

The load-bearing rule. A srflx mapping is created by *the socket that sent the
STUN query*. If we advertise the mapping from socket **S** but then dial the
peer from a different socket **P**, our INITs from P open a *different* mapping
the peer never dials, and the peer's INITs to our S-mapping hit our NAT's filter
(S never sent toward the peer) — so **both directions fail** on anything
stricter than full-cone.

Fix: `gather_srflx` returns each candidate paired with the socket it was
gathered on; the runtime records the first as `DirectCtx.punch` and
`install_srflx_direct` dials the peer's srflx **from that socket**. Now our
outbound INIT (a) rides the mapping we advertised and (b) opens our filter
toward the peer's srflx — exactly what port-restricted-cone needs. (Phase A
keeps dialing via the arbitrary-egress `public_sock`: the public peer has no
filter, so the mismatch is harmless there.)

### 2. Keep the srflx fresh (demux-routed STUN keepalive)

A UDP NAT mapping expires on an idle node (30 s – 5 min). A gather-once srflx
goes stale for a peer that joins later. The keepalive task (`run_srflx_keepalive`,
`ROOMLERD_OVERLAY_SRFLX_KEEPALIVE_SECS`, default 20, `0` = off) re-runs a
STUN Binding on the punch socket every interval — both holding the mapping open
and detecting a change.

The punch socket's `recv_from` is owned by the overlay's demux loop, so the
keepalive can't read replies directly. The demux forwards any datagram that
carries the STUN magic cookie **and is not WireGuard-shaped** to a STUN sink the
keepalive drains. (The two wire shapes are disjoint: WG's 4-byte little-endian
type header leaves bytes 1..4 = 0, a STUN Binding message always has 0x01 in
byte 1 — so a WG data packet whose index bytes collide with the cookie is still
routed as WG.)

The STUN target is **pinned** once at startup (re-resolved only after several
failures): the fleet resolves `coturn.roomler.ai` to several workers, and an
unpinned target would make every DNS rotation look like a mapping change and fan
a network-wide re-trickle every tick. Re-trickle happens **only** when the punch
mapping actually changes; a STUN outage retains the last-known advert.

### 3. Time out a punch that never establishes

A failing punch sends no *data*, so it's invisible to the relay-fallback health
sweep (which watches the `tx`/`rx` data counters), and boringtun stops even
keepalives once the 90 s attempt expires — the carrier would zombie forever. A
lock-free `handshake_complete` flag (`PeerStats.handshake`, latched in
`process_inbound` the instant a session establishes) lets the sweep tear down a
srflx/public carrier that hasn't handshaken within its deadline (**srflx 12 s**,
**public-direct 30 s**) and fall back to relay. Once the handshake latches, the
normal data-traffic health check governs the established link.

### 4. Skip a punch that can't work (NAT-type probe)

Symmetric↔symmetric can never punch (neither can predict the other's per-
destination port). At startup each node probes its NAT mapping type — STUN the
punch socket against **two distinct targets**; same public mapping ⇒ `cone`
(punchable), different ⇒ `symmetric` — and advertises it (`OverlaySrflx.nat`,
surfaced as `NetmapPeer.srflx_nat`). A dialer skips the srflx tier **only** when
**both** ends are symmetric; any `cone`/unknown side still attempts (an unknown
stays optimistic — the tight deadline bounds a wasted try).

### 5. Retry without waiting for a netmap

A decayed failure penalty otherwise only takes effect on the next netmap; a
quiet mesh would never re-attempt direct after a fallback. A re-upgrade tick
(~every 30 s) re-runs the path-monitor decision over the current netmap,
retrying a tier whose penalty has decayed back under the eligibility bar and
driving punch convergence at large install skew.

### The accept side

Both A and C rely on the exit/peer *accepting* an inbound INIT from a source it
couldn't know in advance (a NAT'd dialer's mapping). The demux forwards an
unknown-source WG **handshake INIT** to the runtime, which **cryptographically
authenticates** it (a throwaway `Tunn` performs the full Noise-IK validation —
`parse_handshake_anon` alone proves only a *claimed* key) before installing or
re-pointing the peer onto the arriving socket + source. An authenticated INIT
that traversed both NATs is proof the pair can reach each other, so it clears
the peer's srflx penalty and strikes and books a strong inbound credit on the
path monitor — the packet's arrival is itself the measurement.

While a direct probe is out to that peer, an INIT from an address other than the
probe's (or the carrier's in use) is dropped, not handed to the probe: it proves one
direction only, and the probe's answer may be on its way. The carrier in use goes on,
and the peer's next INIT after the probe's end is taken as above.

## Path selection: the two-plane PathMonitor (CC1 lives on)

Since the overlay consolidation (shadow rc.245 → consumed rc.271 → default
rc.276 → only implementation rc.282), tier selection is a measured decision by
the **PathMonitor** (`tunnel-core/src/overlay/path.rs`), a pure clock-free
module fed at every decision surface: netmap, health sweep, authenticated
inbound INIT, resume, and the ~30 s re-upgrade tick. It keeps the legacy
cascade's guarantees while replacing its reactive counters:

- **Eligibility plane — parity-exact with the legacy cooldowns.** Each tier
  carries a prior `B` (LAN 400 / public 330 / srflx 260 / relay 200). A
  failure books a decaying penalty `W = 2×(B − B_relay)` (400/260/120) with
  half-life **60 s** ordinarily and **900 s** after repeated failures
  (2 strikes for LAN/public, 3 for srflx) — reproducing the old 60 s cooldown
  and 15 min escalated deny bit-for-bit at the decision boundaries. A tier is
  probe-eligible iff `B − P ≥ B_relay`, and because penalties always decay to
  zero, **every tier retries eventually — lockout is impossible by
  construction**. Penalties are keyed per-(peer, tier), so CC1 — a routinely
  missing punch can never poison a proven LAN or public-NIC path — holds
  structurally, not by convention.
- **Ranking plane — advisory.** A quality score `Q` (EWMA, clamped ±100)
  ranks among *already-eligible* tiers: a latched probe credits by measured
  handshake latency, healthy traffic credits slowly, bad sweeps and typed
  carrier deaths debit, an authenticated inbound INIT credits strongly (the
  packet itself is proof of reachability). `Q` may reorder probing among
  eligible tiers but can never delay or advance eligibility itself — locked
  by the `no_q_state_can_delay_or_advance_eligibility` test family.
- **Availability: a gate outside both planes.** A tier is considered only if
  the peer has a dialable candidate for it (`TierAvailability`, built from the
  netmap candidates in `runtime/establish.rs`): a NATed peer has no public
  tier at all. An untried tier carries no penalty, so it always reads
  *eligible*. `roomler why` therefore shows availability as well: an
  unavailable tier reads `—` in ELIGIBLE and `no candidate` in WHY NOT
  (#2089). Before that, a NATed peer's `public yes 330` out-scored the relay
  the pair was actually on, which read as the selector ignoring its best tier.
- **Hysteresis.** Upgrades require a latched shadow-handshake probe
  (promote-on-latch); demotion happens only on a typed `DeathReason` from the
  lifecycle module; voluntary switches are ≥30 s apart per peer. The
  bilateral 60 s LAN punch cadence is pinned in the probe scheduler
  independent of any score (the hibernate-recovery cadence survives mixed
  fleets by construction).
- **An attempt counts only for the sockets and the address it was made with
  (#5336).** The 60 s run from the last LAN attempt, and two events forget it:
  - *Our own sockets are bound anew* (`on_local_rebuild`), but for a peer whose
    carrier stays with its socket (#5346). The attempt left through one that is
    gone. Kept, it held the LAN back behind the second of
    two address changes within a minute, since the return from the first is an
    attempt too. What paces the probes behind a rebuild is the cap of 16 at once
    and the pace of the rebuilds.
  - *The peer no longer names the address a probe is out to* (`probe_outrun`).
    The probe ends as soon as the netmap says so, without a verdict. Left to its
    deadline it would turn away the initiation the peer sends from its new
    address: 33 s without contact instead of 23 s, once in eight measured
    changes. Only the addresses of the peer's own interfaces are asked about.
    The server drops the ones its NAT gives it at every join, and they mostly
    come back as they were.
- **Active revalidation (Stage 2).** The health sweep pokes an established
  carrier with a forced WG rekey when it has been silent > 30 s, or when no
  *initiator-role* handshake has completed in 120 s (initiator-role only —
  a responder session proves the peer can reach us, not that we can reach
  them; the rx-anchored rules are structurally blind to a carrier whose tx
  is dead while the peer's own traffic keeps arriving, field 2026-08-08).
  The question goes out again about every 5 s until it is answered or its
  deadline passes. WireGuard's own timer does that only until an initiation of
  the peer's crosses ours, which a long round trip makes likely; from then on the
  sweep does it (#5173). A repeat never moves the deadline.
  A poke unanswered past the tier's handshake deadline dies
  `RekeyUnanswered` — detection in ~42 s for the VPN-filter class and
  bounded ~2.5 min for the one-way class, vs. the 60/90 s rx-stale backstop
  that never fires at all on the one-way shape. `RekeyUnanswered` books
  **no strike, no penalty, no Q movement**: the rebuild's own outcome is
  the evidence (a failed re-attempt books `HandshakeDeadline` ~12 s later;
  a transient recovers with zero penalty and cannot feed the forced-DERP
  churn escalation).
- **The Major fast lane (#26).** A poke armed by a netstate **MAJOR** — the
  default route moved or addresses vanished, i.e. the VPN-transition
  signature — is judged on `MAJOR_POKE_DEADLINE` (2 s) instead of the tier's
  deadline, and the next health sweep is pulled forward to just past it rather
  than waiting for the 5 s grid. The tier deadlines answer *"can a carrier
  ESTABLISH here?"* (NAT punch + allocation + both grants) and are generous by
  design; re-validating an **already-established** carrier is one round trip,
  and paying the establish-sized price for it WAS the transition hole —
  measured 2026-08-24 as 9 dropped pings on a LAN/Srflx pair and 34 on a
  public one, each matching its tier deadline almost exactly. A Major also
  **re-arms** a poke already in flight (pre-#26 it skipped those carriers, so
  a poke armed seconds earlier by the silence trigger kept the 12-30 s window),
  which is what lets the tight window judge a *fresh* initiation.
  Two bounds keep it safe: only ESTABLISHED **direct** carriers are armed, and
  the chattier addr/iface cause (a virtual adapter blinking, a lease renewal —
  up to once per 3 s for a real move and once per 60 s for a burst that moved
  nothing, vs. at most two Majors per 120 s) still arms its poke on the **tier**
  deadline. The residual hole is now dominated by netstate's own
  debounce (0.75 s, capped at 3 s during a signal storm), which is deliberate
  flap damping — see `MAJOR_PUBLISH_COOLDOWN`.
  ⚠️ The trade: a 2 s window judges ONE initiation where 12 s judges 2-3, so a
  single dropped handshake convicts. That is the right side of an asymmetric
  bet — a false conviction *degrades* the pair to the relay floor and
  re-upgrades (no strike is booked, so the tier stays eligible), while a late
  conviction is 100 % loss for its whole duration. The conviction log line
  carries `from_major=` so the field can measure whether it is ever too eager.
- **The net-change gate (FR-65 P3).** A burst that moved nothing the snapshot
  models (`material=false`: `netstate::diff` found no default-route move, no
  address delta and no capture change) arms the forced poke at most once per
  `overlay_netchange_poke_quiet_secs` (default 60 s). A material delta checks
  the LAN set and pokes at once, whatever ran a moment before
  (`lifecycle::netchange_action`). Before the gate, one 3 s stamp covered both,
  so a VPN adapter gaining its address just after a no-delta burst got no
  regather, no poke and no LAN check.

  ```mermaid
  flowchart TD
      D[netstate delta] --> S{addr or iface signal?}
      S -- "no: route-only" --> RW[route wave only<br/>an erased peer /32 is repaired as before]
      S -- yes --> M{material?}
      M -- yes --> CP[check and poke now]
      M -- no --> F{3 s since the last check?}
      F -- no --> N[nothing]
      F -- yes --> Q{quiet window since the last poke?}
      Q -- yes --> CP
      Q -- no --> C[check only<br/>the silence trigger covers the carriers]
  ```

  What it fixed, read from production `agent_logs` over the 7 days to
  2026-11-03: a Wi-Fi adapter's parameter notifications alone
  (`NotifyIpInterfaceChange` with `MibParameterNotification`, one per address
  family, no route or address signal) made a no-delta burst about 20 times a
  minute on an idle desk. Each one force-rekeyed every direct peer: 112,684
  pokes in a week on one host, peaking at 150 a minute. The rekeys were the
  smaller cost. Each burst also **re-armed** a poke still in flight, and a
  re-arm restarts its deadline, so the chatter postponed the verdict on exactly
  the carriers that had died: 11 carriers behind a full-tunnel capture were
  convicted at +31 s instead of +15 s.

  | Replay of the gate over that week | Before | With the gate |
  |---|---:|---:|
  | Forced pokes, every device | 205,892 | 63,747 |
  | Peak pokes per minute, the noisiest host | 150 | 46 |
  | Revalidation failures that began on a poke the gate drops | 56 of 2,136 | 0 |
  | of those, back on direct within 2 min | 37 | — |

  The cost is the other 19: a carrier that dies inside the quiet window, right
  behind a no-delta poke it answered, waits for the silence trigger instead
  (at most `POKE_SILENCE_AFTER`, 30 s, later). The window is kept above that
  trigger on purpose: anything longer leaves the worst case where it is and
  only sheds pokes. `0` restores the arm exactly as it was
  (`quiet_zero_restores_the_shared_stamp`).

  The field A/B, 2026-11-03, on a Win11 lab guest with the service running as
  SYSTEM. Flipping the uplink's IPv4 interface metric every 3 s for 180 s
  raises the field signature: 61 interface notifications (the first dozen
  read, every one `MibParameterNotification`) and no snapshot delta. Inside
  that storm an IPv6 ULA added to the uplink is the material move and its
  removal the Major; after it, one direct peer's `/32` is deleted three times
  for the route wave.

  | Same guest, same storm | 0.4.197 | With the gate |
  |---|---:|---:|
  | Sweeps of the direct peers in the 180 s storm | 30, one every ~5 s | 4 |
  | Address added → its poke | 3.76 s | 2.84 s; the add came 22 s into the quiet window |
  | Address removed (a Major) → its poke, `from_major` | 0.81 s | 0.78 s |
  | Deleted peer `/32` → back, three times | 0.79, 0.81, 0.80 s | 0.80, 0.79, 0.79 s |
  | Failed revalidations, LAN rebuilds | 0, 0 | 0, 0 |

  Each of the gate's four sweeps is one of its rules firing: the storm's first
  burst, the first burst after the 60 s quiet, the material add and the Major.
  The add's poke is no later with the gate; on both builds netstate took
  about 2.3 s to publish the add.

  On the release, 2026-11-10: 7 days on 0.4.199 to 0.4.208, every device, read
  by the census's `--rekeys` mode ([`stall-watch.md`](stall-watch.md) §7.1).

  | Every device, 7 days | Before: 2026-10-27 .. 11-03 | On the release |
  |---|---:|---:|
  | Forced pokes | 208,210 | 75,857 |
  | Worst minute on any device | 150 | 32 |
  | The three busiest hosts, peak per minute | 150 / 120 / 80 | 26 / 20 / 32 |
  | Failed revalidations, direct / relay | 1,399 / 786 | 809 / 451 |

  A host whose interfaces chatter around the clock now sweeps its direct peers
  about once a minute: the chattiest made 7,486 sweeps in 7,482 distinct
  minutes. A host on two orgs has a gate per org runtime, so it sweeps up to
  once a minute for each.
- **A changed LAN address on Linux (#5336).** The gate above opens on a class
  of signal that Linux never has: `ip -o monitor route addr link` prints the
  changes with no mark of what they are. So the comparison behind it never ran
  there, and a host whose address changed kept its sockets on the old one until
  the control connection came back: 20.8 to 21.5 s in eight measured changes,
  with the pair dark for 23.1 to 48.5 s.

  Linux compares the snapshots instead. Each one holds the addresses *worth* a
  direct socket (`NetSnapshot::lan`, `lan_follow::addresses`), and after every
  change the plane asks one question (`CarrierPlane::follow_change`,
  `lan_follow::Left`): **is one of them left that has its socket?** Only when
  none is, it binds the sockets anew. A rebuild cut every direct carrier of
  every organisation, and asked this way it cut none on a LAN address that is
  still there. Since #5346 a rebuild keeps those by itself
  (`docs/overlay-communication.md`), and the question still spares a container
  host the joins and gathers of every organisation.

  ```mermaid
  flowchart TD
      D[any netstate delta] --> W{is an address worth a socket<br/>left that has one?}
      W -- "yes, or there is none at all" --> N[the sockets stay]
      W -- no --> G{did all of them stand there<br/>before, beside one that had?}
      G -- no --> P{is the pace free, or is there<br/>no socket at all?}
      G -- yes --> T[wait until it is there alone<br/>for 10 s: the lost one<br/>may come back]
      P -- yes --> R[bind the direct sockets anew,<br/>once for all organisations]
      P -- no --> L[look again when it is, with<br/>the addresses as they are then]
      T --> L
      L --> W
  ```

  | What happens on the host | The sockets |
  |---|---|
  | its address changes, the old one gone first or with it | move at once |
  | the new one comes first, and the old one goes later | move 10 s after the old one went |
  | an address comes, and there is no socket at all | are bound: at once after a start without a network, and 5 s behind the resume's own bind when that one found no address. If the address stood there without a socket before the sleep, 10 s after it came: a cable that comes a moment later is in the same bind |
  | its address goes, and the same one comes back, with no other one in between | stay: Linux compares a bound address by its value, so the socket works again |
  | it only gains one: a cable beside the Wi-Fi, a card for a cluster's pods, a failover address | stay. The new one gets its socket with the next control connection (`CarrierPlane::follow_lan`), as before |
  | containers, services, VPN clients and IPv6 addresses come and go | stay |

  What is worth a socket cuts both ways. An inside address that counted would be
  "one left" and keep a host whose own address changed off its LAN, so each kind
  has its cell in that direction too
  (`nothing_but_a_lan_address_keeps_the_sockets_where_they_are`).

  | An address | Worth a socket | Why |
  |---|---|---|
  | on a network card, or on the bridge, bond, VLAN or container link the host's traffic leaves by | yes | a LAN peer reaches the host there |
  | of a container bridge, a veth, a pod network, a dummy with service addresses | no | nobody outside the host reaches it |
  | of a tunnel, by its kind and not its name: any VPN, on a TUN or a TAP, and our own | no | it is no LAN |
  | on a dead link: an address given by hand stays when the cable is pulled | no | nobody reaches the host there (`operstate`) |
  | link-local, or IPv6 | no | the direct LAN sockets are IPv4 |
  | a `/32` beside another address of the same interface | no | it moves between hosts (keepalived, kube-vip) |

  The pace (`lan_follow::Pace`) is for a host whose own address never rests: at
  once, then not within 30 s of any other rebuild, and each one right behind the
  last doubles that, to 5 minutes at the most. A host without any socket has no
  carrier to lose, so its first try waits only 5 s behind the last rebuild; one
  that got no socket either goes by the pace. An address that waits is not
  forgotten. The look behind a new control connection asks no pace, so the
  slowest case is what every change was before.

  Still only the control connection's look follows these, as every change before:
  - one of two cards changes its address, and the other keeps its own;
  - an address comes back after another one took over: one that stood there
    without a socket was alone for more than 10 s, or a new one came in the gap;
  - a second LAN on a bridge, bond or VLAN the traffic does not leave by, a
    host connected by one while a full-tunnel VPN has its default route and the
    one to the server, and a modem that carries raw IP;
  - a cloud machine with two `/32` on one card;
  - a bridge whose network cable is pulled while a guest's port on it lives: the
    kernel calls that link up, so its address counts as left;
  - a host with `overlay_shared_carrier = false`, the rollback switch.

  The log says once why the sockets stay: "a LAN address has no direct socket,
  and the sockets stay", or "no LAN address is left that is worth a direct
  socket".

  ⚠️ Do not ask the monitor for its marks (`ip monitor label`). It would open
  the gate above for every line. One container that comes and goes prints
  dozens, and is a material change both times, which the gate answers at once
  with a forced revalidation of every direct carrier: the storm of the table
  above again, on every container host. An iproute2 from before the word
  (3.10) refuses it, and that host would have no monitor at all.

  CI drives the whole road on a real kernel, in a network namespace of its own
  (`the_sockets_follow_a_real_kernels_addresses`, two organisations on the
  shared sockets). "Bound" is until each organisation has its join with the new
  address ready to send; on a host whose address changed, the server hears it
  when the control connection is back. One run on a PC, 2026-12-27:

  | Step | Measured |
  |---|---|
  | another address, beside an inside bridge that keeps its own | 3.0 s |
  | bridges, a veth, service and failover addresses, a TUN, a TAP, IPv6, come and go for 40 s | 13 changes heard, no rebuild |
  | another address comes beside it, and the first one is gone for 4 s | no rebuild |
  | the monitor's child ends just before the change | 1.7 s |
  | the new address first, then the old one goes, right behind a rebuild | 27.0 s, the pace |
  | an address comes to a host that has no socket at all, 8 s behind the resume's bind | 5.0 s |
- **Demote-follow (#27) — the other end.** Fast conviction on ONE end is not
  enough, because a transition's outage is `max(both ends)`, not `min`. The end
  whose network did **not** change gets no Major, so it has no fast lane at all
  and waits out `POKE_SILENCE_AFTER` (floored by the ~25 s WG keepalive) plus
  its tier deadline. Measured 2026-08-24: the transitioning host demoted in
  2.3 s, its peer took **67 s**, and the pair was 100 % dark in BOTH directions
  for the whole gap — our frames were dropped by the peer's `DerpMux::deliver`
  (no conn for a peer it still held on direct) and the peer's replies rode the
  path we had abandoned.

  So an inbound `/derp` frame that no local conn can route is now a **signal,
  not a silent drop**: a peer only relays once it has demoted, so we follow it
  onto DERP immediately (`RelayCoordinator::follow_peer_to_derp`). This is the
  carrier-layer twin of WireGuard endpoint roaming, which already existed for
  the direct plane (`carrier_plane` `SessionRoam`) and never for DERP.
  ⚠️ A follow also **suppresses the direct tier it left** (#29). Without that,
  make-before-break re-promotes the moment its probe latches, the peer keeps
  relaying, the follow drags us back, and the pair flaps on MBB's cadence —
  field 2026-08-25, every 60 s for hours, starting the minute the follow
  shipped. A latched probe proves a path *carries*; it says nothing about
  whether the peer intends to **use** it, and the peer's own frames are the
  better evidence. `on_peer_relayed_instead` books the penalty but deliberately
  **no Q slam** — nothing died and the path may be fine.
  ⚠️ The penalty ALONE does not hold, and believing it did cost a second field
  round: `suppression_half_life` pins LAN-under-MBB to `H_ORDINARY` (60 s) by
  the P8 never-strand rule, while MBB re-probes every ~70-80 s — so the tier is
  eligible again by the next probe and the flap simply resumes. It therefore
  also opens a hard `RELAYED_INSTEAD_HOLDOFF` window during which every direct
  tier is **ineligible outright**. That is the honest shape anyway: where the
  peer *is* is a fact, not a quality score. Every follow re-arms the window, so
  it self-extends while the peer stays away and lapses once it stops relaying —
  the next probe then promotes normally and nothing is stranded.
  ⚠️ And the window **escalates** (3 → 6 → 12 min, capped at `H_ESCALATED`),
  because a FIXED holdoff only moves the flap to its own boundary: the field
  showed a pair retrying at exactly 3 min once the holdoff shipped. A gap
  longer than `RELAYED_INSTEAD_MEMORY` resets it to the base rung, so a one-off
  transition never inherits an escalated window.

  It is safe to act on because the relay **stamps** the source pubkey from the
  sender's authenticated registration — it is not sender-chosen — so the signal
  can only name a node registered in this network whose ACL permits reaching
  us; an unknown pubkey is ignored outright. Bounds: no-op when already on
  DERP, one follow per peer per `DERP_FOLLOW_COOLDOWN`, and — unlike a server
  force-DERP escalation — **no TTL pin and no `roles` override**, so the pair
  re-upgrades normally once the network settles. Both `deliver` drop classes
  now carry counters (`DerpMux::drop_counts`); they were silent, which is why
  this cost a day of field time to find.

  **Since FR-139 the follow asks before it moves** (next section). What is above
  still says why a follow exists and what a strike means. What changed is that a
  frame alone moves no pair off an established carrier and books no strike.
- **A route must not outlive the conn that consumes it (#32).** The mux's
  `src_pubkey → {wg, tunnel}` table is written by the vend methods, replaced
  "last one wins", and was never cleaned — it relied entirely on a dropped
  `DerpConn` closing its channel, which is the invariant `deliver` assumes and
  nothing enforced. `DerpConn` now retires its own route on drop. ⚠️ Only its
  OWN slot and only if still its own sender (`Sender::same_channel`): a rebuild
  registers the new conn *before* the old one drops, so a blind clear would
  unregister the LIVE consumer, and the WG and tunnel routes are independent —
  a carrier going away must not take R4's tunnel route with it.
- **WireGuard is its whole header, never its first byte (#2002).** The mux splits each
  inbound payload between the WG and tunnel routes with `payload_is_wg_or_disco`
  ([`derp_frame.rs:39`](../crates/remote_control/src/derp_frame.rs#L39)), and the server's
  relay reads the same function to decide what its tunnel shaper applies to
  ([`modules/network/src/derp.rs:1090`](../crates/modules/network/src/derp.rs#L1090)). It
  read the first byte only, 1..=4, and quinn **greases QUIC's fixed bit** by default
  (RFC 9287): an end whose peer advertised the parameter clears the bit on about half of
  what it sends, so a tunnel short header can open on any byte below 0x40. Measured over a
  2 MiB echo between the two DERP endpoints: 1,881 of 3,761 datagrams greased, **151
  (4.0 %) opening on a WireGuard type byte** (2.6 % on another run). Those went to boringtun, which discards
  them, so every `quic-derp-v1` stream lost them, and they slipped past the tunnel shaper.
  Two halves, either of which suffices between two fixed builds: the classifier takes
  WireGuard only with its whole 4-byte header, a type and three zero bytes, which a
  greased packet matches only if its random connection ID also opens on three zero bytes;
  and the DERP endpoints advertise no greasing, so nobody greases toward them
  (`derp_endpoint_config`, [`quic.rs:254`](../crates/tunnel-core/src/transport/quic.rs#L254);
  the measurement is `quic_over_derp_never_clears_the_fixed_bit`,
  [`quic.rs:1546`](../crates/tunnel-core/src/transport/quic.rs#L1546)).
  ⚠️ During a rollout an old peer still advertises greasing, so a fixed build still
  greases toward it, and the old peer still reads by the first byte: the old-to-fixed
  direction is clean at once, the fixed-to-old one once the old end upgrades.
- **A retired Hive frame is dropped and counted, never `Unrouted` (FR-137 S-B1).** FR-90's
  Hive replica streams put `RMHIVE01` · a 12-byte tag · a QUIC packet on a DERP payload
  ([`derp.rs:188`](../crates/tunnel-core/src/transport/derp.rs#L188)). Hive is parked and no build sends one, but a 0.4.199
  peer still does, so `deliver` drops such a frame FIRST and counts it in `hive_drops()`
  ([`derp.rs:630`](../crates/tunnel-core/src/transport/derp.rs#L630), [`derp.rs:545`](../crates/tunnel-core/src/transport/derp.rs#L545)).
  Left to the tunnel/WG split below it, the frame would reach a tunnel's QUIC endpoint,
  boringtun or `Unrouted`, and `Unrouted` sends the overlay after a healthy DIRECT pair onto
  the relay, with a hold-down that grows to 15 minutes. The test is
  `a_parked_hive_frame_is_dropped_and_never_unrouted`
  ([`derp.rs:1019`](../crates/tunnel-core/src/transport/derp.rs#L1019)). ⚠️ Nothing outside `derp.rs` reads `hive_drops()`, so
  `roomler status` does not print it. ⚠️ The stub goes only once no deployed agent can send
  the magic: past the rollback reach of the last release that compiled Hive
  ([retired-names.md](retired-names.md#reserved-after-fr-90-was-parked-fr-137)).
- **The counters are readable (#32).** `drop_counts()` shipped with the signal
  and was surfaced nowhere for a day, so a real 2026-08-25 transition could only
  be argued about from an absence of log lines. `NodeStatus.derp_inbound_drops`
  carries `(unrouted, backpressure)` and `roomler status` prints a `derp drops`
  line when either is non-zero — silent at zero, because a permanent zero line
  is noise, but after a transition `unrouted` is the first thing to read. The
  `follows` line under it says what those frames came to (FR-139).
  Since FR-148 D52 each `/derp` socket's drop line carries the same two counts,
  its mux's own, beside the two outbound ones and with each count's move since
  the line before ([every drop on the relay path](overlay-communication.md#every-drop-on-the-relay-path-and-where-it-reports-fr-148-d52)).
  ⚠️ Cumulative since daemon start: **diff two readings**, never judge the
  absolute. ⚠️ And measure on a host whose network actually moves — the
  reference box saw zero.
- **`/derp` recovery walks immediately (#28).** A VPN transition kills the
  `/derp` WS too, and every DERP build attempted while it is down is
  *withheld* — `try_build_derp` refuses over a dead WS, because a carrier born
  there convicts one-way and rebuilds forever. Those peers are carrier-less the
  moment the WS returns, and the establish walk is what re-floors them. So the
  reconnect now wakes the runtime (`MuxEvent::Recovered`, **edge-triggered** so
  the startup `mark_up` is silent): it opens a short fast-walk window and pulls
  the fallback tick into it — the same two levers the netstate-Major lane uses,
  and for the same reason. Without the window `install_peers` runs only every
  6th tick (~30 s); without the pull-forward the window's first walk still waits
  out the 5 s grid. Field 2026-08-24: the WS was back in **1.5 s** and the floor
  took **5 s** more.
- **A DERP carrier no longer convicts under a coturn diagnosis (#28).** It is
  raw WG over the pubkey-addressed `/derp` WS — no allocation, no relayed port,
  nothing to "re-allocate" — yet all four relay death messages asserted TURN
  causes, and pointing "stale coturn port?" at a DERP carrier once sent the
  field hunting through coturn for hours. `kind=` made the truth *available*;
  the sentence now says it. On DERP the one-way cause is specifically **"the
  peer is not reachable over /derp"** — its WS is down, or (pre-#27) it never
  followed us here — which is a different investigation entirely.
- **Resets.** An endpoint change (roam) clears penalties, strikes, and `Q` —
  new endpoints make old evidence stale. The holdoff of a follow stays, and so do the
  addresses that lost data ([below](#what-is-held-against-an-address)). Forced-DERP remains a **server
  override**: the monitor annotates the pinned window and never selects
  against it, because only the server can flip both ends of a pair
  atomically.

`ROOMLERD_OVERLAY_PATHMON` (default `on`) now governs only telemetry
verbosity (the 10-min decision summaries); selection is always
monitor-driven — rollback is a release revert, not an env flip.

### Verify, then follow: the demote-follow is make-before-break (FR-139)

A `/derp` frame from a peer held on another carrier says that the peer *may*
have left it. A restarting peer sends one without having left: the first send of
the DERP floor it builds at birth, let go when its `/derp` socket registers, about
47 ms after it re-handshook on the LAN. Followed at once, that frame unregistered
the session the peer had just made. Measured on 0.4.207: 9 of 10 restarts split a
LAN pair for 15.7 s, and an idle pair stayed on `/derp` for a whole holdoff.

So the follow is a question first
(`crates/tunnel-core/src/overlay/runtime/follow.rs`). The carrier that holds the
peer stays installed and answering while it is asked with a forced rekey
(`poke_handshake`). An established path answers in one round trip. A question can be
lost like any datagram, so it goes out again every 500 ms until it is answered or 2 s
old. Unanswered for 500 ms, a `/derp` carrier is built in the make-before-break probe
slot. The first verdict that holds wins (`follow_tick`):

| Verdict | When | Then |
|---|---|---|
| **stay** | the rekey is answered, or the peer's own initiation came in on the carrier since the frame and was answered; and that is believed (below) | drop the probe, book nothing. A give-up that proves it wrong books it after all ([below](#what-a-follow-books)) |
| **moved** | an IP packet decrypts on the `/derp` probe | promote the probe and book the strike, with the holdoff or with the carrier's own 60 s ([below](#what-a-follow-books)) |
| **moved** | 2 s passed since the first question (`MAJOR_POKE_DEADLINE`) without an answer, and the probe latched | the same |
| **gone** | 15 s passed (`STAMP_PROBE_DEADLINE`) and nothing above held, or 4 s when the carrier answered and is not believed | drop the probe, book nothing; the carrier's own death path decides |

```mermaid
stateDiagram-v2
    [*] --> Asked: a /derp frame from a peer held on a direct carrier
    Asked --> Stay: the rekey is answered, or the peer initiates
    Asked --> Probing: 500 ms unanswered, the /derp probe is built
    Probing --> Stay: the rekey is answered, or the peer initiates
    Probing --> Moved: an IP packet decrypts on the probe
    Probing --> Moved: 2 s unanswered and the probe latched
    Probing --> Gone: 15 s and nothing proven
    Stay --> [*]: no strike
    Moved --> [*]: probe promoted, strike booked
    Gone --> [*]: no strike
```

```mermaid
sequenceDiagram
    participant A as A, restarted
    participant L as LAN
    participant D as /derp
    participant B as B, silent
    A->>L: handshake initiation from the new daemon
    L->>B: B's LAN session answers it
    A->>D: one stray frame, about 47 ms later
    D->>B: B holds no DERP connection for A
    alt the switch is off, or an older release
        B->>B: installs DERP, unregisters the LAN session, books a strike
        A->>L: data
        L-xB: dropped, UNREGISTERED receiver index
        Note over A,B: split until A's 15 s retry, or a whole holdoff on /derp when A is idle
    else verify, then follow
        B->>L: a forced rekey on the LAN session
        L->>A: A answers it
        Note over B: stay, nothing sent over /derp, no strike
        A->>L: data
        L->>B: decrypted on the LAN session
    end
```

- ⚠️ **The `/derp` probe is built late, not only kept quiet.** A registered
  session answers the peer's stray initiation, and a peer on an older release that
  gets a `/derp` frame past its promote grace follows it, break-before-make.
- ⚠️ **A latch is not a move.** Two probes that met each other latch and exchange
  keepalives. Only a peer's *active* carrier sends IP packets, so a packet moves the
  pair at once and a latch only after the 2 s.
- ⚠️ **The peer's own initiation on the carrier is an answer** (`peer_init_answered`). A
  peer that has just restarted sends from its `/derp` floor until its direct handshake is
  through. Over a slow direct path its packets are there before it can answer the
  question, and would read as a move. By then the carrier has answered its initiation,
  and the peer takes the carrier into use on that answer: to leave it now is to split the
  pair. This holds up to a round trip of about 1.3 s. Above that the packets come before
  the initiation too: a strike and a stay on the relay, and no split.
- ⚠️ **A `stay` is believed once in 60 s** (`FOLLOW_STAY_MEMORY`). A path can pass
  handshakes and drop data, and a peer that left it for `/derp` still answers the
  question there: an initiation is always answered from a relay (#33). Its answer says
  the path carries a handshake, not that the peer uses it. A second follow of the same
  carrier within 60 s therefore turns the order round. The `/derp` probe goes out at
  once, and the peer's own packets on it move the pair. The question follows only after
  1 s (`FOLLOW_ASK_LATE`), because it can pull the peer back onto the path it left. Its
  answer proves nothing and ends the follow at 4 s (`FOLLOW_PACKETS_WITHIN`). Its
  **silence** still proves a dead path: then a latch moves the pair, 3 s after the frame,
  also when the peer has nothing to send.
- **What a peer can make this end send:** one follow a peer at a time and one per 5 s
  (`DERP_FOLLOW_COOLDOWN`), and in each at most four handshake initiations on the
  carrier. The `/derp` probe adds one, and boringtun repeats it every 5 s only while
  the carrier stays silent.
- **A frame that comes while a direct probe is in flight is owed, not lost**
  (`Installed::follow_owed`). That probe has the slot, for up to 30 s. The follow starts
  when it settles without replacing the carrier.
- ⚠️ **A promoted probe brings the peer's subnet routes back** (`keep_subnets`). The
  health check can convict the carrier while the probe is out, and that removes the peer
  from the crypto-routes, its approved subnets included. The promotion restores what the
  netmap approves now, so a route revoked meanwhile stays gone. It writes nothing when
  the routes still hold: an install would drop an exit peer's split default until the
  next reconcile. The same holds for a stamp probe and for a direct upgrade.
- **A relay carrier is not asked.** A pair on TURN or an org relay is probed at once
  and moves on the latch: a relay-to-relay move splits no pair and books no strike.
  Until the latch the old relay keeps the traffic, where it used to be dropped first.
  One that took a `/derp` link's place less than 15 s ago **is** asked (#5312): the peer
  goes over a moment later than this end, and its `/derp` frames until then are no move.
- **A follow is about one carrier**, the one installed when the frame came
  (`Installed::since`). If another replaced it, the follow ends with no verdict. A
  direct initiation from the peer takes the probe slot from a follow.
- **A peer with no carrier, or with one that never handshook, is followed at once**,
  as before: there is no session to protect. So is a peer held on a relay while a direct
  probe has the slot.
- ⚠️ **An end that follows at once asks for the handshake itself** (#3618). The frame that
  it follows is mostly the peer's own question, the first of the `/derp` floor that a
  starting daemon builds. No session was there to answer it, and WireGuard repeats a
  question only after 5 s. Where the peer's was the smaller key, nobody else asked before
  that: a restart on a TURN pair was dark for 5.0 s in 5 of 5. Now the follower asks as
  soon as its `/derp` carrier is in, whichever key is the smaller. That is enough against
  a peer of any release.
- **And a `/derp` carrier asks again** (`WgDevice::ask_again`): the end whose turn it is
  to ask repeats its first question after 0.5, 1 and 1.5 s, for as long as the carrier has
  no session. That is for the floor, and for the link that a pin of the server's puts in
  its place. It is for a peer of an older release, which follows and does not ask. It is
  also for a question that never went out, because `/derp` registered too late for it. The
  queue sheds data that waited for 100 ms
  ([FR-18](fr/FR-18-carrier-queue-discipline.md)). A question may wait for 0.5 s there, as
  long as this end does before it repeats it (`waited_too_long`): where `/derp` needs more
  than 100 ms to come up, the first one used to be lost at every start. ⚠️ Both are
  `/derp` frames. A peer from before FR-139 that holds this end on a direct carrier follows
  one, so against such a peer a direct way that proves itself later than `/derp` comes up
  can cost the follow that it used to cost at 5 s.
- ⚠️ **An end that has just answered the peer's question asks nothing for 0.5 s**
  (`SendPeer::question`, #3618). Both ends can ask in one moment, as when two daemons
  start together. Each then answers the other's question, and its own
  is still good, but boringtun keeps it only until this end asks once more. With a packet
  waiting it did so at once, at both ends, and each refused the answer that was on its way:

  ```mermaid
  sequenceDiagram
      participant A
      participant B
      par both ask in one moment
          A->>B: question a1
      and
          B->>A: question b1
      end
      par each answers the other
          A->>B: answer to b1
      and
          B->>A: answer to a1
      end
      Note over A,B: before: each asked anew here, for the packet that waits,<br/>and so forgot a1 or b1 and refused its answer, again and again
      Note over A,B: now: neither asks, both answers are taken, both sessions stand
  ```

  Two runtimes with 60 ms each way to `/derp` took 1.0 to 1.35 s for the first echo that
  way, on Windows and on Linux alike. If the answer is lost, this end looks once more after
  the 0.5 s, and asks if something still waits (`WgSender::wake_waiting`).
- **A resume and a Major net change clear the relayed-instead holdoff** and its
  strikes (`PathMonitor::on_resume`). Where the peer was before the world moved is
  no evidence of where it is.

#### What a follow books

The holdoff (3, 6, 12, then 15 minutes, #30 and #31) is for a pair whose two ends do not
agree: this end's carrier still told it of the peer, and the peer relays all the same.
Where the carrier had gone silent by itself, the peer's frame says only what this end's
own health check was about to find. The first such follow therefore books what that check
books, a strike and 60 s (`PathMonitor::on_death`), and no holdoff (#5213). It is
remembered for 30 minutes (`RELAYED_INSTEAD_MEMORY`): **any further follow in that time
books the holdoff, silent or not**, and climbs. A path that goes again and again gets
60 s, then 3, 6, 12 and 15 minutes (`PathMonitor::on_silent_follow`).
`carrier_was_silent` decides which carrier was silent, for both ways to follow:

| The direct carrier, when the frame came | Silent |
|---|---|
| never finished a handshake | yes |
| had brought the peer's packets, then nothing for more than 7 s, and nothing since | yes |
| brought something in the last 7 s, or since the frame | no |
| answered a question in the last 60 s (`FOLLOW_STAY_MEMORY`) | no |
| latched, and never brought a packet: a path that passes handshakes and nothing else | no |

7 s is one sweep and the 2 s of `MAJOR_POKE_DEADLINE`. What it tells apart depends on whose
packets are lost:

| Lost | What this end hears until the peer gives up | The first follow books |
|---|---|---|
| only this end's packets | the peer, up to its last 5 s sweep: it gives the path up because nothing comes back, and still sends on it | the holdoff |
| only the peer's packets, and this end only answers | nothing: it is as silent as on a dead path, and this end cannot tell the two apart | 60 s |
| both ways | nothing, for about 10 s or more: the peer gives up after three silent sweeps | 60 s |

- ⚠️ **A `stay` that this end's own sweep proves wrong is booked after all**
  (`stay_was_wrong`). Take a path that passes handshakes and loses data both ways. The end
  that dials promotes it on the handshake. The peer stays on `/derp`, and its frame reads as
  a *stay*, because the path answers the question. A few seconds later the third one-way
  sweep gives the path up. As a plain give-up that is 60 s, and no more the next time,
  because each latch clears the strikes: about 20 s dark in every 80. So it books what a
  follow books, when the frame asked about this very carrier in the last 60 s, the carrier
  answered, and it brought no packet since. A carrier that never brought one gets the
  holdoff. One that had brought some before the question counts as silent: 60 s once, then
  the holdoff.
- **And a give-up without a frame is remembered too**, because this end asks by itself
  ([below](#a-path-that-passes-handshakes-and-loses-data)): 60 s the first time, then a hold
  on the address that lost the data. It is no word of the peer's, so it is not in the holdoff
  of a follow, and neither climbs on the other's ladder.
- ⚠️ **Silence is cheap once, not each time.** Take a pair in which only the end that
  follows can dial, and that end only answers, as in a download. If its path loses the
  peer's packets for 25 s in every 150 s, 60 s each time would change the pair's carrier
  about 47 times an hour. With the holdoff from the second follow on it is about 11 times,
  and about 9 with the holdoff from the first (from a model of the timers, not measured).
- **Whom it is for:** a pair in which only one end can dial, such as a laptop behind CGNAT
  and a server with a public address. If the server gave up first, the laptop followed, and
  the holdoff kept the only end that can dial from dialing. A pair in which both ends can
  dial never waited for it: a probe is answered in a holdoff too.
- **With `ROOMLERD_OVERLAY_FOLLOW_MBB=0`** nobody asks the carrier. A path that passes small
  packets only then reads as a silent one too, and gets the 60 s once before the holdoff.
  With the question on, it is answered there, and the next follow books the holdoff.
- **The 60 s are for the tier that was left**, and the holdoff is for every direct tier. After
  a first silent follow off a public address, srflx may be dialed on the next walk.
- **A longer outage costs more than 60 s.** This end dials after 60 to 90 s. If the path is
  still dead then, each dial that fails is a strike on top of the follow's own, and the
  third strike on srflx (the second on a public address) is 15 minutes. An end that gave up
  by itself has always paid that. In a holdoff nobody dials, so the same outage cost no
  strike there.
- **An older peer** stays bare until its next walk, and its frame comes that much later.
  After a loss of only this end's packets that delay can pass the 7 s. Then this end takes
  the carrier for a silent one, once.
- **Which one it was:** `booked="own-penalty"` or `booked="holdoff"` on the line of the
  follow, or of the give-up (`direct carrier didn't establish`). In `roomler why` the holdoff reads `HELD DOWN`, and the 60 s is the tier's own
  `penalty`. A give-up that this end found by itself has words of its own
  ([below](#what-to-read-when-an-address-is-held)).

#### A path that passes handshakes and loses data

Each handshake on such a path succeeds, so the pair goes direct, goes dark, gives the path
up and dials it again. A frame of the peer's says so only when it comes after the 15 s
promote grace and before the give-up at 18 to 23 s. A peer that sends nothing but its 15 s
ping manages that in roughly one round of three. A peer that hears this end comes onto the
path too and sends none, and one that left `/derp` for TURN sends none either. Such rounds
cost a plain 60 s each, about 20 s dark in every 90, for as long as the path stayed so. And
on a LAN they never led anywhere else: the first address of the peer's on a network of ours
is dialled, and it was the same one each time.

So this end asks by itself (`only_handshakes_pass`, #3618). A direct carrier that never
brought a data packet gets a forced rekey at its second one-way sweep. If the third gives it
up and the question was answered, the give-up is remembered for the **address** it went to
(`PathMonitor::on_lost_data`), without its port, because a NAT changes that. A question that
nothing answered books nothing more: 60 s, as ever.

"Data packet" takes in the empty ones, because WireGuard answers by itself, below the peer's
firewall, its ACL and its OS, and in every release:

| WireGuard sends | When | It says |
|---|---|---|
| an empty packet | every 25 s, whatever else is sent. Not while a handshake of its own waits for the answer | the peer's data arrives here |
| an empty packet | about 10 s after the peer sent last, if data of ours came in after that | data arrives both ways |
| what it sends, on the old session | until a data packet of ours arrives on the session that we asked for | ours does not arrive there yet |

Each has an exception. A packet that comes in the 250 ms timer tick of the peer's last own one
is never answered, if none follows it: on a LAN the first one after a handshake is such a packet.
And after eight questions in a row that no data confirmed, the peer changes over without
proof, so the last row proves nothing after a run of questions.

A peer that is on a path that works has therefore sent one before the second sweep, 13 s
after the dial at the earliest. A peer that comes late costs what it cost before.

| What a direct path loses | What happens | What it costs |
|---|---|---|
| the data of both ends, or of the end that dials | this end gives it up 18 to 23 s after the dial | a frame past the grace: the holdoff at once. None: the address is remembered |
| the data of the end that does not dial | the same, and there never is a frame | the address is remembered |
| the data, but only after some came through at each dial | given up after three sweeps, and never asked: the carrier did bring data | 60 s each time, as before |
| the data of one end, on a pair that was direct already | ⚠️ nobody gives it up. The peer's own ping arrives every 15 s and starts the count again, and the peer sends too little to count | nothing, and both ends are dark for as long as it lasts: 180 of 180 s in the lab. Only a better address ends it, and one that is held is not dialled for what is left of its 15 minutes |
| only long packets | ⚠️ small ones pass and a transfer hangs. Only QUIC-over-TURN notices (#2819) | nothing |
| nothing. Only this end has something to say, and the peer's firewall drops the answer to its ping | given up after three sweeps, on a path that works | 60 s each time, with an exception (below) |

- **18 to 23 s holds if this end sends in each sweep.** An end with nothing but its 15 s
  ping is never counted: no question, no give-up. In the first row a frame of the peer's
  moves such a pair, in the second nothing does.
- ⚠️ **The last row can be remembered after all.** The peer's 10 s start anew when something
  of ours reaches it. If a net change on this host makes it ask within 10 s before the second
  sweep, or if the peer's one empty packet is lost, this end asks and is answered.
- ⚠️ **An empty packet does not end the one-way count**, though that would save the pair of
  the last row. A pair that loses long packets, with the same firewall, looks the same from
  here: the empty packet answers this end's own ping, which is short. In a model of the
  timers the count frees that pair within 15 s in 400 of 400 runs. If an empty packet
  counted as an answer it would in 27 of 400, and the rest stay as they are for as long as
  the path does.
- **A Major net change voids the question**, this end's own and the one a frame asked. An
  answer from before it says nothing of the path that is there now.
- `ROOMLERD_OVERLAY_DATA_PROOF=0` turns this section off on its own node: 60 s each time, no
  address is remembered, and a question outlives a Major change. It does not bring
  `supports_overlay_echo` back into the join, which no release after rc.347 reads. With
  `ROOMLERD_OVERLAY_FOLLOW_MBB=0` this end asks nothing either.

##### What is held against an address

Per peer and tier the monitor keeps the addresses that lost data, each for an hour after it
last did (`LostData`, `path.rs`). The walk passes a held one by and takes the next in the
same order, on every direct tier (`resolve_open_candidates`).

| This end is on | The tier's first loss | Every later one in that hour, on whichever address |
|---|---|---|
| a relay | the 60 s of any failure, then the address is dialled once more | that address is held for 15 minutes |
| a direct path of a lower tier that works | the address waits 15 minutes, for a dial of ours and of the peer's | the same |
| nothing at all, or a relay that has not shaken hands within 15 s | nothing is held | nothing is held |

- **A relay that reaches nobody is no reason to wait** (`MUTE_RELAY_AFTER`): the peer may be
  gone from the relay and on the LAN. The 15 s are for the relay that each give-up puts in,
  because a walk can come in the same tick. A relay that worked once and has died since is
  replaced after 15 to 20 s of this end's own packets, after about 90 s if it has none to
  send, and the new one never shakes hands.
- **The tier stays open.** An address that never lost data has nothing against it, so a peer
  that moves is dialled as soon as ever. And while the list has an entry, a dial that nobody
  answers costs the plain 60 s, never the 15 minutes of repeated failures: it may be the miss
  of the address that was dialled in the other's place.
- **From a relay the peer is always answered**, held or not. The relay stays until the path
  has proved itself or was given up, so an answer costs nothing (#33). A dial of the peer's
  that loses data does not prolong a hold, or a peer on an older release, which dials every
  90 s, would keep this end away from a path that has healed.
- **A Major net change, a resume, or a rebuild of this end's own sockets lifts everything
  once**, because the path starts here. The address is dialled again at once, below a path
  that works too. If it loses data again it is held at once.
- **What changes at the peer changes nothing here**, for the addresses that lost data: neither
  a Major net change on its side, which this end does not see, nor new addresses. A control
  socket that reconnects takes the public address back and advertises it again, and a NAT
  gives it another port: a hold that ended with that would be none.
- **Eight addresses a tier.** The ninth takes the place of the one that lost data the longest
  ago, and that one is like new then. A peer that goes round among nine or more addresses
  which all lose data is dialled on each of them as often as before.
- **A LAN address that is held is no LAN** for two peers behind one public address
  (`srflx_hairpin_pointless`): they dial each other's public address then.

⚠️ **The price.** No sign says that an address has healed, except a dial.

- **It is found on the first walk after the 15 minutes**, on a relay and in place of a direct
  path that works. Where the LAN heals once in 92 minutes and no network changes, that is 272 s
  an hour less on the LAN with both ends on this rule, with a srflx path beside it or none.
  Beside a peer on an older release it is 94 s with such a path and nothing without.
- **A LAN that never heals, beside a srflx path that works, costs four dials an hour**, 80 s
  dark. Between two ends without this rule it is 712.
- **The next address can wait for a quarter of an hour.** A give-up that a frame of the
  peer's asked about books the holdoff of a follow and holds no address, and it takes two
  without a frame. Beside a peer that sends nothing but its 15 s ping, the next address had
  its turn after 4 to 15 minutes, half the time within 7.5, and the relay carried in
  between. That is from a model of the timers, which gives back what a lab pair did on
  0.4.260: 11 dials in 30 minutes, 303 s dark, and nothing on the second address.
- **A pair whose addresses heal and fail in turns can have less good time than before.** In
  the clearest such run of the model 5928 good seconds in 2 hours became 5281 with both
  ends new, while the dark ones went from 586 to 316. Beside an older peer it was 5830 and
  626: a little worse in both. In the worst of 14000 runs 2233 good seconds became 825 and 548
  dark ones 360, because the holdoff of a follow fell on rounds in which the path was good.
- **A peer on an older release keeps half of the gain away.** It goes on dialling the held
  address, this end answers from its relay, and the pair is dark for those 20 s. It ends when
  the peer updates.

An hour of one end that dials, the relay under it and every handshake answered at once: the
real `PathMonitor` asked at its own times, and not a measurement
(`an_hour_on_paths_that_lose_data`, `path.rs`). First with the switch off, then on:

| The peer's addresses | Dials, off | on | Seconds dark, off | on | Seconds on one that works, off | on |
|---|---|---|---|---|---|---|
| one on the LAN, which loses data | 40 | 5 | 800 | 100 | 0 | 0 |
| one on srflx, which loses data | 40 | 5 | 800 | 100 | 0 | 0 |
| both of these | 80 | 10 | 1600 | 200 | 0 | 0 |
| one on the LAN which loses data, and a second one that works | 40 | 3 | 800 | 40 | 0 | 3420 |
| one on the LAN which loses data, and one on srflx that works | 61 | 8 | 620 | 80 | 2670 | 3480 |

And over 14000 made-up worlds of 2 hours each, with addresses that come, go, lose data and heal,
net changes on both sides and unanswered dials, in seconds an hour:

| | Before | This end new, the peer older | Both new |
|---|---|---|---|
| on a path that carries data | 1812 | 2027 | 2063 |
| dark | 420 | 202 | 91 |
| dials, both ends | 31.6 | 20.7 | 14.3 |

##### What to read when an address is held

| Where | Words |
|---|---|
| the line of the give-up, `direct carrier didn't establish` | `booked="address-remembered"`: 60 s, and the hour has begun. `booked="address-held"`: 15 minutes on a relay too. `dst` is the address |
| `roomler why <peer>` | `HELD OFF` with the tier, the address and the seconds, unless the pair is on that address. `HELD DOWN` is the holdoff of a follow, for every direct tier |
| `roomler peers --json`, a tier in `why` | `lost_data_ip` and `lost_data_s`: the held address that is dialled again first. `blocked_by: loses-data` where the tier has no other |

`HELD OFF` says something about the path, never that the peer relays: look for a firewall or a
VPN at either end that passes handshakes and drops the rest. An older `roomler` with a newer
daemon prints `loses-data` as the tier's reason and not the line. A newer one with an older
daemon prints neither.

**Old meets new.** A roll is a mixed fleet, and the end that restarts is the end
that just updated. The switch, `ROOMLERD_OVERLAY_FOLLOW_MBB=0`, brings the follow without
a question back on its own node only, and that node then reads as the old release here:

| The end that restarts | The silent end | What happens |
|---|---|---|
| any release | verifies | no split: the silent end's question is answered |
| this release | older | no split where the stray frame is not sent; in one ordering it still is, and then as in the next row (below) |
| older | older | split, then the holdoff: the silent end follows the stray frame |

**The restarted end sends no stray frame** (P2), which is what protects a silent end on
an older release. The `/derp` writer drops a frame that was queued before its socket
registered, for a carrier a direct one has replaced since (`is_stray`,
`agents/roomlerd/src/derp.rs`; `DerpMux::superseded` reads the route the floor retired
when it was dropped). `ROOMLERD_OVERLAY_DERP_QUIET=0` sends it, as before. The restarted
end says so in one INFO line a peer and socket, `overlay derp: dropped what was queued
before /derp registered`. ⚠️ When the socket registers *before* the LAN carrier is up, 1
of 10 restarts on 0.4.207, the frame still goes out, and an older silent end follows it.
Where the frame overtakes the LAN initiation that costs a strike and no split. Where the
initiation is first, as on a relay slower than the LAN, the follow drops the new LAN
session and the pair splits for about 15 s, as between two older ends.

**What to read.** `roomler status` prints a `follows` line
(`NodeStatus.follow_verdicts`) when a follow has ended: `stay` climbing at a peer's
restart is the follow doing its job, `moved` without a network move is what to look
into, and `legacy` counts follows taken with the switch off. Each verdict is one log
line, `overlay relay: follow verdict`, with the carrier (`was`), `poke_ms`,
`probe_ms` and, on a `stay`, `inited` (true with no `poke_ms`: the peer's own
initiation settled it): `moved` at WARN, `stay` and `gone` at INFO, which a packaged Linux
daemon's default level does not write.

## Phase D: the relay tiers

The relay is coturn TURN, optionally upgraded to QUIC-over-TURN. **Single-relay**
(peer → coturn relayed addr → allocation owner) is the primary path and needs
only ONE allocation, which sidesteps the both-allocate hairpin entirely.

The role split is by **UDP capability, not pubkey**: the UDP-blocked side becomes
the **anchor** (it can still allocate over the TURNS/TCP-443 fallback) and the
UDP-capable side becomes the raw-UDP **dialer**. The signal is simply whether the
peer advertised `srflx_endpoints` — a successful STUN round-trip *is* proof that
raw UDP to coturn works, so both ends compute the same roles with no extra wire
field. Pubkey order is only the tie-break when both are UDP-capable.

That leaves exactly one pair the tier cannot serve: **both** ends UDP-blocked —
there is no side left to be the raw-UDP dialer. That case is now covered by
**DERP** (tier D″, shipped default-ON in rc.203): a pubkey-addressed WebSocket
relay at `/derp` on `roomler.ai:443` where **both** peers dial *out* over
TCP/TLS, so no UDP, no inbound reachability, and no coturn permission model is
involved at all. It is NAT-type agnostic by construction. Because a `DerpConn` is
pinned to one peer pubkey, raw WireGuard rides it correctly — unlike single-relay,
which must force QUIC so the anchor can reply to a symmetric dialer's
coturn-observed port. Full protocol, security model, and diagrams:
[`docs/overlay-communication.md`](./overlay-communication.md).

The historic cross-NAT `REKEY_TIMEOUT` on the **both-allocate** fall-through was
root-caused (live coturn diagnostics) as a **worker co-location** failure — the
two allocations landing on *different* coturn workers — not a defect in the
carrier itself: relay-to-relay hairpin and full WG over two same-worker
allocations both verify green. Single-relay avoids it by using one allocation;
DERP avoids coturn entirely.

**A DERP stamp moves a live TURN carrier (#2820, agent 0.4.175).** A pair's relay strategy is
the server's per-edge stamp in its netmap row (`relay_strategy`), and the
coordinator reads it when it **builds** a link. A healthy link never asked again,
so a pair on TURN kept TURN after the server re-stamped it DERP, until it happened
to churn. Two stamps make that wrong: FR-115 P4c-1's, when an org crosses its relay
allowance (TURN is not throttled, DERP is), and P7's churn pin, which rides the
same verdict (`fan_pair_verdicts`). `RelayCoordinator::stamp_to_derp`
(`crates/tunnel-core/src/overlay/relay_link.rs`), asked from the keep-the-relay
paths of `install_peers` (`maybe_probe_stamp_to_derp`,
`crates/tunnel-core/src/overlay/runtime/establish.rs`), builds the DERP carrier
on the live mux and **probes** it: the carrier waits in the make-before-break
probe slot (`WgDevice::start_relay_probe`) while TURN keeps the pair's traffic,
and `sweep_upgrade_probes` promotes it over the TURN carrier only once a
handshake over `/derp` has latched. The one-byte permission nudge goes out over
`/derp` first and the initiation 500 ms later, so a peer that follows us there
(demote-follow, on any agent) has its DERP carrier up when the handshake arrives.
A peer probing at the same moment answers on its own probe.
⚠️ **The stamp alone is never enough to move.** It says both ends *support* DERP,
not that the peer's `/derp` is up: the verdict and the grant both decide on
`supports_derp`, and the measured `derp_ws_ok` rides a ~20-minute netcheck, too
stale to gate on. Field 2026-10-26: the first version installed the DERP carrier
straight over TURN, released the allocation the peer was dialing, and a peer whose
`/derp` had never opened sat with no carrier for 12 minutes, where 0.4.172 kept
the pair on TURN. Now a peer that does not answer within 15 s keeps the pair on
TURN, and is not probed again for 10 minutes (`STAMP_PROBE_BACKOFF`).
A node that has no `/derp` of its own open (its floor off, its STUN working) opens it
on the stamp and probes once it registers; one that cannot hold it reports so, and the
pair keeps TURN (#2992, [overlay-communication.md](overlay-communication.md),
*Lazy connection*).
⚠️ Only an installed **TURN** carrier is probed, and only on the server's stamp,
never on a local derivation. A direct carrier, an org relay, a pair with another
probe in flight and a pair still being established are left alone: DERP is a
fallback tier, not a destination.
⚠️ **There is no way back by regrade.** The promotion forgets the pair's relay state
(`commit_stamp_derp`), as a direct promotion does. It adopts no `Derp` strategy, so
when the stamp turns again (the org back under, the pin lapsed) the pair stays on
DERP, the floor every fleet pair is born on, until its next re-establishment reads
the stamp afresh. Measured both ways (field 2026-10-26): in every run one end
probed and the other, on an older agent or not, followed the nudge. So the
DERP→TURN regrade (`derp_regrade_due`, break-before-make until #5312) fired on the prober
alone. That left the follower with no carrier for 18 s, and the pair back on DERP
by demote-follow anyway.
⚠️ The forget also clears a slot the move would otherwise leave behind. A peer that
followed us abandoned the TURN leg, so a health sweep that runs before the probe is
promoted can convict our TURN carrier, and on any relay death it re-requests.
That request's slot outlived the promotion: a tracked peer is skipped by the stamp
and the regrade alike, and a later build from it would have installed over the
carrier the probe had just proved.
⚠️ The move costs one direction a short window. Promoting drops the old carrier
(`WgDevice::promote_direct_probe` replaces the peer, and the old peer's drop aborts
its receive task), so whatever the other end still sends over TURN is lost until it
moves too. **A probe is promoted the moment its handshake latches** (#2952): the
latch on the receive path wakes the runtime (`PeerStats::latch_wake`, armed on every
probe by `WgDevice::insert_probe`), which runs the same post-promote steps as the
fallback tick. The tick (`FALLBACK_TICK`, 5 s) still sweeps, for deadlines and as
the floor. Which direction pays depends on who probes:
- **Both ends probe:** the two latches are about a round trip apart, and so is the
  loss, on the later end's outbound.
- **The peer follows:** the follower drops its TURN leg on the nudge, so the
  **prober's** outbound is lost until its probe latches: the 500 ms the initiation
  waits, plus a round trip. The follower's traffic flows through the probe session
  meanwhile. An older agent always follows. Two agents with #2952 can land here too:
  the stamp reaches both in one fan, and if one end's nudge arrives before the other
  end has acted on its own stamp, that end follows instead of probing. Which case a
  pair gets is that race.
  ⚠️ That holds for a follower before FR-139. Since then it keeps TURN and answers from
  a `/derp` probe of its own ([verify, then
  follow](#verify-then-follow-the-demote-follow-is-make-before-break-fr-139)), so both
  ends move on a latch and this case reads as the one above. It follows at once only
  while a direct probe has the slot. Either way it asks for the handshake itself, so the
  prober's probe latches on that and does not wait out its own 500 ms.
- **One end on 0.4.175–0.4.177**, which still promotes on its tick: both probe,
  and the gap is however far that end's tick falls behind the latch, up to 5 s.

Field, on two nodes holding a live TURN pair, with a ping across the move (every 200 ms
on 2026-10-26, every 50 ms on 2026-10-27). The rows of 0.4.273 are 10 moves of two daemons in
a lab, with a ping every 100 ms from each end. "No gap" there is no 0.35 s without an echo,
at either end:

| Build | Case | Promotions | Lost |
|---|---|---|---|
| published 0.4.175 (2026-10-26) | both probe, on their ticks | 2.6 s apart (`probe_ms` 1641, 4274) | 2.6 s |
| published 0.4.177 (2026-10-27) | both probe, on their ticks | 0.73 s apart (916, 1644) | 0.70 s |
| a tick-promoting prober (#2820 case C, 2026-10-26) | the peer follows | the prober's next tick (`probe_ms` 5002) | ≈ 5 s, from the logs (no ping that run) |
| #2952 (2026-10-27) | both probe, at the latch (`via="latch"`) | 1.4 ms apart (503, 503) | **nothing** |
| #2952 (2026-10-27) | one end's nudge won the race; the peer follows | the prober at its latch (504) | **0.57 s** |
| published 0.4.273 (2027-01-01) | both probe, 3 moves | 15 ms apart (532, 213 to 216) | no gap |
| published 0.4.273 (2027-01-01) | the peer follows on a probe of its own, 4 moves | the prober at its latch (61 to 63) | no gap |
| published 0.4.273 (2027-01-01) | the peer follows at once, beside a direct probe, 3 moves | the prober at its latch (117) | no gap |

Sending the initiation sooner (or again, early) would shrink the follower case
toward a round trip as well. The 500 ms exists so a follower's DERP carrier is up
before the initiation arrives; a dropped initiation waits out boringtun's 5 s
retransmit.

The same applies to every make-before-break upgrade: a relay → direct probe was
also promoted on the tick, and now promotes at its latch.

### A path too small for a full packet (#2819)

A full overlay packet is 1,280 B, 1,312 B as WireGuard. Over QUIC-over-TURN it is about
1,382 B on the wire (1,344 B on the raw relay, 1,340 B direct). An uplink of 1,280 B that
loses fragments carries none of these and every small packet, so a pair there connected,
answered pings, read healthy, and moved 0 B of TCP.

quinn notices. More than three bursts of loss in which only large packets went make it
lower the connection to 1,200 B, and from then on it refuses a full packet
(`TooLarge`). ⚠️ **That is no verdict on the path.** The same happens on a healthy path
that loses a few packets, because a lost packet with a longer acknowledgement in it is
"larger" than each one that arrived since. And a lowered connection stayed low for good:
`RelayUdpSocket` told quinn not to ask the path for sizes. So a pair on a good path could
lose its bulk traffic after a few minutes, too.

| Step | What happens | Where |
|---|---|---|
| Ask | A lowered connection asks for the room back at once, then every 2 s while full packets wait for it (else with its keep-alive, every 8 s): one probe of 1,350 B, three tries. Any QUIC peer acknowledges it, whatever its release. It is the smallest size at which quinn has room for a full packet, and 6 B more than the longest one needs. A connection that was not lowered asks nothing | `overlay_datagram_transport_config` (`crates/tunnel-core/src/transport/quic.rs`), `RelayUdpSocket::asking_sizes` |
| Heal | The probe arrives: full packets pass again, on the same carrier. Bad luck costs about a round trip, and a narrow moment is over with the first question after it | quinn |
| Judge | No room for 10 s on end (`QUIC_NO_ROOM_DEADLINE`) with no recovery in between, and at least nine probes lost in that time (`QUIC_NO_ROOM_PROBES`), which are three searches: the path is too small. quinn calls a probe lost only when a packet sent after it was acknowledged, so an outage is not taken for a small path. One WARN names the pair, and its row reads `stalled` | `Carrier::too_small` (`crates/tunnel-core/src/overlay/wg.rs`) |
| Move | The probe of the section above asks the peer over `/derp`, behind a frame as long as a full packet. TURN keeps the small packets until the peer answers there, and stays if it does not | `move_too_small_to_derp` (`crates/tunnel-core/src/overlay/runtime/establish.rs`), `DerpConn::open_with` (`crates/tunnel-core/src/transport/derp.rs`) |
| Stay | For 30 minutes (`TOO_SMALL_HOLD`) a new establishment of the pair takes `/derp` and asks for no relay, while `/derp` is up and the peer has not left a probe there unanswered in the last 10 minutes (`STAMP_PROBE_BACKOFF`), and no other pair's question was lost there in that time (below). Else a relay is asked for in the same sweep: one that passes small packets is better than none. The pair asks over `/derp` again once it is back, or the 10 minutes are over. Forgotten when nobody answers on a new `/derp` carrier, on a rebuild of the direct plane (another network), and when a TURN carrier got its room back; a new TURN carrier says nothing about the path | `RelayCoordinator::note_too_small`, `keeps_to_derp` (`crates/tunnel-core/src/overlay/relay_link.rs`) |

⚠️ **A handshake over `/derp` does not prove that a full packet passes there.** `/derp` is
a TCP connection, which cuts its frames to the path where it learns the size: from the
interface, from a router that clamps the MSS, or from an ICMP answer. On a narrow hop that
says nothing, a long segment is lost each time it is sent again, and all behind it waits,
small packets and the node's other pairs too, until the relay ends the socket after 90 s. A
handshake fits there every time. Run with a real TCP over such a hop, three connections in
a row took the handshake and none of the full packets, and each time the pair would have
come back. So the first frame of each `/derp` carrier the pair is to rest on is as long as
a full packet (not that of the floor beside a relay it has asked for). It is one TCP stream
to the relay and one on to the peer: the handshake arrives behind that frame or not at all.
The frame has the head of a WireGuard cookie reply and the wrong length: the peer needs
nothing new to drop it, like the byte that opens every relay carrier, and no relay holds it
back as it does bulk. On such a path the question itself holds up the node's `/derp` for
those 90 s. The narrow way out is the node's, so each of its pairs on TURN comes to the same
question. One that was not answered keeps the others from asking for the same 10 minutes
(`derp_takes_no_question`), and from resting on `/derp` when they are established anew. Then
they ask together: 90 s in 10 minutes for the node, and not for each pair. Where a pair was
answered in that time the way takes long frames, and another peer that says nothing holds
nobody up.

How well the two are told apart, measured with quinn's own code in virtual time: an hour
each of bulk and of light traffic over a path of 60 ms, with 0.1 to 20 % of all packets
lost, evenly or in spells of 200 ms. The verdict never fell, though quinn lowered the
connection up to 521 times in the hour, and it was without room for at most 2.6 % of the
time.

Longer spells are the hard case: one that loses most packets for a second or more takes all
probes of a search. Bulk over the same path, at 5 and 10 % mean loss, in spells of 1, 2 and
4 s that lose 70 %, 36 h in all:

| Lost probes that count as the proof | Verdicts on a path that is whole |
|---|---|
| three, one search (as first built) | 13 |
| six | 11 |
| **nine** | **1** |

On a path that stays small the verdict falls about 15 s after the path narrowed with light
traffic, and 25 s with bulk.

⚠️ What this does not cover:
- **A radio with such spells** can still be taken for a small path. The pair then goes on over
  `/derp`, which works, until it is established anew.
- **A path that is whole again while `/derp` is asked** (15 s at most): the pair moves all the
  same.
- **A peer that is just not on `/derp`** looks like such a hop. If no other pair was answered in
  the 10 minutes before, the node's other pairs keep TURN and their small packets for as long.
- **The other end does not know.** One that restarts in the half hour may ask for its relay as
  ever and take the pair back to TURN, until the next frame this end sends over `/derp` brings
  it there again: one bounce, and small packets wait for as long as this end is silent.
- **Each end judges what it sends.** An older peer whose own way out is small still sends
  into it for as long as its connection lives.
- **The raw relay and the direct carriers.** They have no acknowledgement of their own, so
  nothing notices there. No carrier socket sets or clears DF. An uplink whose own MTU is
  small sends all of them in fragments, and where fragments pass they arrive. A narrow hop
  further on is another matter: Linux sets DF on a UDP packet that fits the path MTU it
  knows, so a hop that says nothing loses it even if it would let fragments pass.
- **The way back.** As after every move of the section above, the pair rests on `/derp` until
  it is established anew. That may be TURN once the 30 minutes are over. Their end alone
  takes no carrier that works, whether the pair moved to it or was rebuilt on it.

`ROOMLERD_OVERLAY_QUIC_TOO_SMALL=0` turns all of it off, for the carriers built after it.

## Worker co-location — one pick, everywhere (invariant I6)

Any two ends that must meet on a coturn worker MUST select that worker with
the **same function over the same key**. This is an *invariant*, not an
optimisation, for two reasons:

1. **SNAT asymmetry drops cross-worker traffic.** The coturn generic hostname
   is one A record per worker, so each side resolving independently routinely
   lands the two allocations of one pair on different workers. Relay↔relay
   traffic between workers then straddles their public interfaces — and the
   dual-public-IP worker's SNAT asymmetry (buildhost answers from a different
   source IP than the one dialed) breaks it outright: that is the
   both-allocate `REKEY_TIMEOUT` above, and the same failure seen on
   corp↔corp double-relay remote-control sessions (2026-07-14 stall-bursts).
2. **Even where it survives, cross-worker adds a public-internet hop** to a
   path that is already the slowest tier.

Three subsystems make this selection, and since P6 of the overlay
consolidation they share **one implementation** —
`crates/remote_control/src/worker_pick.rs` (`pick_worker_fnv1a`: retain
IPv4 → sort → dedup → FNV-1a 64 of the key `% len`; `pick_index_fnv1a` for
fixed configured lists):

- **overlay broker** (`crates/modules/network/src/overlay.rs`): computes the pick
  authoritatively over a 300 s-cached resolve of the worker set, appends it
  as `&pin=<ip>` to the granted TURN URLs, and hands the *same* result to
  both ends of the pair (the `pair_key` is symmetric by construction);
- **overlay client** (`tunnel-core` `relay_link::pick_worker`): recomputes
  the same pick over its own DNS resolve as the fallback when a grant
  carries no pin;
- **remote-control TURN creds** (`turn_creds::issue_for_session`): orders one
  session-picked worker's URLs first in the creds issued independently to
  controller and agent, so both ICE stacks converge on it.

Agreement is byte-pinned: the shared module and every consumer carry
**golden-vector tests** asserting the same literal picks (grep
`worker-pick golden vector`), so a drifted or re-localised implementation
fails CI rather than splitting pairs in the field. Ops note: source-routing
buildhost's dual-IP SNAT would de-risk failure mode 1 but not obsolete the
invariant — the extra hop (reason 2) remains.

## NAT lab (for field-validating Phase C)

The direct-tier failure modes only reproduce behind real NATs. The lab uses two
throwaway libvirt VMs on the **buildhost** utility host (never a prod cluster node),
each behind its own nftables NAT gateway:

- `masquerade` ≈ endpoint-independent mapping + address-and-port-dependent
  filtering ≈ **port-restricted cone** — the punchable case.
- `snat --random-fully` ≈ **symmetric**.
- low `conntrack` UDP timeouts force the stale-srflx case; `conntrack -F` forces
  a mid-punch mapping rotation.

Server = prod `roomler.ai` (already wire-capable); test daemons run the branch
build via `--config` with `ROOMLERD_OVERLAY_SRFLX=1` set only on them. The
matrix: cone↔cone punches ≤ ~10 s (both `Direct`, zero coturn allocations for
the pair); cone↔symmetric attempts once then relays; symmetric↔symmetric skips
up-front to relay; install skew converges via the re-upgrade tick; stale-srflx
re-trickles; and a same-LAN pair / Phase A path / flag-unset default stay
unchanged. See the P5 VM-field-test recipe for the enrollment + systemd
mechanics.
