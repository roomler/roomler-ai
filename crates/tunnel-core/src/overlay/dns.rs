// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Phase 2 MagicDNS — a tiny split-DNS resolver.
//!
//! Overlay names (`<node>.<magic_domain>`, or a bare `<node>` label the OS sends
//! with the search domain) are answered locally from the netmap's name→overlay-IP
//! map; every other query is forwarded to an upstream nameserver and relayed
//! back verbatim. The runtime binds it to the node's own overlay IP on :53 and
//! points the roomler interface's DNS there (Tailscale uses a dedicated
//! `100.100.100.100`; the node's own overlay IP avoids an extra NIC-address
//! assignment for v1). On a Mac it leaves :53 to macOS and listens on two
//! ports of its own (#5308, [`super::dns_hand_over`]).
//!
//! Hand-rolled A/AAAA-record codec — no DNS-library dependency. We only need to
//! parse the first question and build a single answer for a hit; misses relay
//! the raw bytes upstream, so the full RR machinery never has to exist here.
//!
//! Dual-stack: an `AAAA` query for a known node answers its **derived** overlay
//! IPv6 ([`derive_overlay_v6`]) — same map, no v6 state. Default-on;
//! `ROOMLERD_DNS_AAAA=0` (read by the runtime into
//! [`DnsConfig::answer_aaaa`]) reverts to A-only, the mixed-fleet escape hatch:
//! an old peer's OS doesn't own its derived v6, so v6 toward it blackholes —
//! happy-eyeballs apps fall back to A, strictly-sequential ones may hang.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use super::dns_hand_over::{DNS_PORT, DnsHandOver, HANDED_PORT, RESOLVER_PORT, ResolverUp};
use super::router::derive_overlay_v6;
use super::udp_recv::recv_error_is_transient;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

/// Shared `node-name → overlay-IPv4` map, updated by the runtime as the netmap
/// changes (includes the node itself).
pub type NameMap = Arc<RwLock<HashMap<String, Ipv4Addr>>>;

/// FR-72 P6 — the label this resolver answers for its own liveness probe:
/// `<PROBE_LABEL>.<magic_domain>`. Underscore-prefixed so it can never collide
/// with a node name (`dns_label` never produces one).
///
/// ⚠️ The hosts fallback must never write this name. Resolving it proves the OS
/// reached THIS resolver; if the fallback could satisfy it, the probe would be
/// answering itself and the ladder could never climb back to DNS.
pub const PROBE_LABEL: &str = "_roomler-probe";

/// Resolver configuration. Cheap to clone (the map is an `Arc`), so each query
/// gets its own task without blocking the receive loop on a slow upstream.
#[derive(Clone)]
pub struct DnsConfig {
    /// Where to bind + serve: the node's overlay IP, on the port
    /// [`resolver_at`] says (53, or a Mac's own).
    pub bind: SocketAddr,
    /// Tenant DNS suffix, lowercased, no trailing dot (e.g. `myorg.roomler.net`).
    pub magic_domain: String,
    /// Upstream resolver for non-overlay queries.
    pub upstream: SocketAddr,
    /// name → overlay IP.
    pub names: NameMap,
    /// Answer `AAAA` for known nodes with their derived overlay IPv6. `false`
    /// (the `ROOMLERD_DNS_AAAA=0` escape hatch) answers NODATA instead.
    pub answer_aaaa: bool,
    /// #5308 — a Mac's hand-over of port 53, with the second socket it needs.
    /// `None`: the resolver is on `bind` alone.
    pub hand_over: Option<HandOver>,
}

/// #5308 — what a Mac's resolver knows of its utun's hand-over of port 53
/// ([`super::dns_hand_over`]).
#[derive(Clone, Debug)]
pub struct HandOver {
    /// The utun's side, told while the sockets are there.
    pub utun: Arc<DnsHandOver>,
    /// Whether port 53 of our address is the resolver's to answer
    /// ([`resolver_at`]).
    pub port_53: bool,
}

/// #5308 — where this node's resolver listens, and with which hand-over.
/// `utun` is the device's ([`super::tun::TunIo::dns_hand_over`]): with none the
/// resolver is on port 53 of `own`, as on every OS but macOS.
///
/// An organisation may name one of its own machines as its nameserver. On that
/// machine port 53 of the overlay address is that DNS server's, so it is not
/// handed over: its clients keep it, and a query we forward there reaches it
/// instead of coming back to us for ever.
pub fn resolver_at(
    own: Ipv4Addr,
    upstream: SocketAddr,
    utun: Option<Arc<DnsHandOver>>,
) -> (SocketAddrV4, Option<HandOver>) {
    match utun {
        None => (SocketAddrV4::new(own, DNS_PORT), None),
        Some(utun) => {
            let port_53 = upstream != SocketAddr::from((own, DNS_PORT));
            (
                SocketAddrV4::new(own, RESOLVER_PORT),
                Some(HandOver { utun, port_53 }),
            )
        }
    }
}

/// Parse an upstream nameserver — accepts a bare IP (`"1.1.1.1"`, defaults to
/// port 53) or `host:port` (`"1.1.1.1:53"`). `None` if neither parses.
pub fn parse_upstream(s: &str) -> Option<SocketAddr> {
    if let Ok(sa) = s.parse::<SocketAddr>() {
        return Some(sa);
    }
    let ip: std::net::IpAddr = s.parse().ok()?;
    Some(SocketAddr::new(ip, 53))
}

/// Serve until the task is aborted (the runtime's teardown). Best-effort about
/// the bind (it needs `:53` privileges + the address on the NIC) — but it RETRIES
/// rather than giving up, so a transient holder cannot cost the whole process,
/// and a socket that fails for good is rebound rather than abandoned (#2213).
///
/// FR-72 P2. The bind used to log once and return, which made one momentary
/// conflict permanent: the resolver stayed off for the daemon's entire lifetime,
/// with nothing scheduled to try again. Field-measured on the dev box, where a
/// daemon restart raced its own dying predecessor for the port and lost:
///
/// ```text
/// 20:57:13  INFO magicdns: resolver up               bind=<a>:53   (org A)
/// 20:57:13  INFO magicdns: resolver up               bind=<b>:53   (org B)
/// 21:03:17  WARN magicdns: bind failed; resolver off bind=<b>:53   AddressAlreadyInUse
/// 21:03:18  WARN magicdns: bind failed; resolver off bind=<a>:53   AddressAlreadyInUse
/// ```
///
/// Both orgs, five hours dead — while a probe minutes later bound the same
/// address on the first try. Nothing was holding it any more; nothing asked.
pub async fn run(cfg: DnsConfig, bound: tokio::sync::watch::Sender<bool>) {
    let addr = cfg.bind;
    match cfg.hand_over.clone() {
        None => run_with(cfg, bound, move || UdpSocket::bind(addr), serve).await,
        Some(h) => {
            let bind = move || std::future::ready(BesideMacos::bind(addr, HANDED_PORT, &h));
            run_with(cfg, bound, bind, serve_beside_macos).await;
        }
    }
}

/// #5308 — a Mac's resolver beside macOS' own DNS proxy: its sockets, and the
/// utun told that they are there. The fields are dropped in this order, so the
/// utun stops handing over before the sockets go.
struct BesideMacos {
    _up: ResolverUp,
    /// Where macOS asks us.
    system: Arc<UdpSocket>,
    /// Where the utun hands port 53; `None` where that is another server's.
    handed: Option<Arc<UdpSocket>>,
}

impl BesideMacos {
    /// All of them, or none: with one refused, the caller tries again.
    fn bind(system: SocketAddr, handed_port: u16, h: &HandOver) -> std::io::Result<Self> {
        let handed = SocketAddr::new(system.ip(), handed_port);
        let system = Arc::new(bind_beside_others(system)?);
        let handed = match h.port_53 {
            true => Some(Arc::new(bind_beside_others(handed)?)),
            false => None,
        };
        Ok(Self {
            _up: h.utun.resolver_up(h.port_53),
            system,
            handed,
        })
    }
}

/// A UDP socket on one address, bound also while another program holds the port
/// on every address. `SO_REUSEADDR` is what macOS asks for that, and it still
/// refuses a second socket on this same address: a second copy of us is told
/// so. (`SO_REUSEPORT` would let it in, and the newest would get the queries.)
fn bind_beside_others(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let bind = || {
        let sock = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        sock.set_reuse_address(true)?;
        sock.set_nonblocking(true)?;
        sock.bind(&addr.into())?;
        UdpSocket::from_std(sock.into())
    };
    // The caller's line names the first socket's address only.
    bind().map_err(|e| std::io::Error::new(e.kind(), format!("{addr}: {e}")))
}

/// [`serve`] on each socket of [`BesideMacos`], until one fails: then all are
/// bound afresh.
async fn serve_beside_macos(cfg: DnsConfig, socks: Arc<BesideMacos>) {
    let system = serve(cfg.clone(), socks.system.clone());
    match socks.handed.clone() {
        None => system.await,
        Some(handed) => tokio::select! {
            () = system => {}
            () = serve(cfg, handed) => {}
        },
    }
}

/// [`run`] with the bind and the serve loop injected, so a test can take the
/// socket away the way a failed receive does.
///
/// #5308 — `T` is what a bind gives: one socket, or a Mac's ([`BesideMacos`]).
pub(crate) async fn run_with<T, B, BF, S, SF>(
    cfg: DnsConfig,
    bound: tokio::sync::watch::Sender<bool>,
    bind: B,
    serve: S,
) where
    B: Fn() -> BF,
    BF: std::future::Future<Output = std::io::Result<T>>,
    S: Fn(DnsConfig, Arc<T>) -> SF,
    SF: std::future::Future<Output = ()>,
{
    loop {
        let sock = bind_until_up(&cfg, &bound, &bind).await;
        // P5 S4b — tell the runtime the resolver is actually listening, so it
        // only steers the "." catch-all at this address when there IS a live
        // resolver. Steering "." at a dead :53 would blackhole ALL DNS (worse
        // than the leak we're closing), so the exit-DNS steer is gated on this.
        //
        // ⚠️ This can now fire LATE — after the runtime's initial wait gave up.
        // The runtime therefore keeps watching it and installs the steer when it
        // flips, instead of reading it once. A `watch` (not a `oneshot`) is what
        // makes the late arrival observable at all. `send_replace` stores the
        // value even while no receiver is alive.
        bound.send_replace(true);
        info!(bind = %cfg.bind, domain = %cfg.magic_domain, "magicdns: resolver up");
        serve(cfg.clone(), sock).await;
        // #1363 — the socket is gone: say so NOW, not at the next failed bind.
        // The status reads this for the whole session, and a resolver that
        // sat in its rebind loop used to read as bound because only the first
        // bind was ever reported. The OS steer does not follow it (one-way,
        // see the runtime's tick): this is a report, not a revoke.
        bound.send_replace(false);
        // #2213 — never just exit. The runtime keeps the OS steer for the
        // whole session (it only ever reacts to a LATE bind), so a resolver
        // that returned left the steer pointing at nothing: the magic domain
        // blackholed host-wide, and under an exit's "." steer, every name.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Bind `cfg.bind`, retrying until it works.
async fn bind_until_up<T, B, BF>(
    cfg: &DnsConfig,
    bound: &tokio::sync::watch::Sender<bool>,
    bind: &B,
) -> Arc<T>
where
    B: Fn() -> BF,
    BF: std::future::Future<Output = std::io::Result<T>>,
{
    let mut attempt: u32 = 0;
    loop {
        match bind().await {
            Ok(s) => return Arc::new(s),
            Err(e) => {
                // WARN once, then DEBUG: a permanently-held port (a real DNS
                // server on the host) must not write a WARN every 30 s
                // forever, but the first failure is worth seeing.
                if attempt == 0 {
                    // Report not-bound so the runtime withholds the OS steer.
                    // Steering at a resolver that never bound blackholes the
                    // magic domain host-wide (NRPT is registry-global).
                    bound.send_replace(false);
                    warn!(bind = %cfg.bind, %e, "magicdns: bind failed; retrying");
                } else {
                    debug!(bind = %cfg.bind, %e, attempt, "magicdns: bind still failing");
                }
                // Retry FOREVER, capped at 60 s. A squatter that goes away —
                // the case actually measured — then heals itself, and the
                // cost of being wrong is one timer per minute. The task is
                // aborted by the runtime teardown, so this cannot outlive it.
                let backoff = Duration::from_secs(2u64.saturating_pow(attempt.min(5)).min(60));
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(backoff).await;
            }
        }
    }
}

/// Answer queries on `sock` until it fails for a reason that IS about it.
///
/// #2213 — a reply to a port the DNS client had already closed (it gives up
/// on a slow answer and retries from a new one) draws an ICMP port-unreachable,
/// which Windows reports on the NEXT receive ([`recv_error_is_transient`]).
/// Field, 2026-10-14: both Windows exit clients' resolvers exited on it within
/// ten seconds of the exit's "." steer pointing every query at them.
async fn serve(cfg: DnsConfig, sock: Arc<UdpSocket>) {
    let mut buf = [0u8; 1500];
    loop {
        let (n, from) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) if recv_error_is_transient(&e) => {
                debug!(%e, "magicdns: receive reported an earlier datagram; serving on");
                continue;
            }
            Err(e) => {
                warn!(%e, "magicdns: recv failed; rebinding the resolver");
                return;
            }
        };
        let query = buf[..n].to_vec();
        let sock = sock.clone();
        let cfg = cfg.clone();
        // Per-query task so a slow upstream can't stall other queries.
        tokio::spawn(async move {
            if let Some(resp) = build_response(&query, &cfg).await {
                let _ = sock.send_to(&resp, from).await;
            }
        });
    }
}

struct Question {
    /// Lowercased, dot-joined, no trailing dot.
    qname: String,
    qtype: u16,
    /// Offset just past the question (start of the answer section).
    qend: usize,
}

/// Decide the reply for one raw query.
async fn build_response(query: &[u8], cfg: &DnsConfig) -> Option<Vec<u8>> {
    let q = parse_question(query)?;
    // Only intercept address queries (A=1, AAAA=28); pass everything else on.
    if q.qtype == 1 || q.qtype == 28 {
        let domain = cfg.magic_domain.trim_end_matches('.').to_ascii_lowercase();

        // In our zone: `<label>.<domain>` — we're authoritative, so a miss is
        // NXDOMAIN (never leaks the overlay name upstream).
        let in_zone_label = if domain.is_empty() {
            None
        } else {
            q.qname
                .strip_suffix(&format!(".{domain}"))
                .filter(|p| !p.is_empty())
        };
        if let Some(label) = in_zone_label {
            // FR-72 P6 — the ladder's probe. `<PROBE_LABEL>.<domain>` is
            // answered by THIS resolver and by nothing else, so a runtime that
            // resolves it through the OS knows its steer actually reaches us.
            //
            // ⚠️ It must be a name the hosts fallback never writes, or the
            // probe would answer from its own fallback and the ladder could
            // never climb back to DNS — a check that cannot fail.
            if label == PROBE_LABEL {
                let self_v4 = match cfg.bind.ip() {
                    std::net::IpAddr::V4(v4) => v4,
                    std::net::IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
                };
                return Some(match q.qtype {
                    1 => build_a(query, q.qend, self_v4),
                    _ => build_status(query, q.qend, 0), // NODATA for anything else
                });
            }
            let names = cfg.names.read().await;
            return Some(match names.get(label) {
                Some(ip) if q.qtype == 1 => build_a(query, q.qend, *ip),
                Some(ip) if cfg.answer_aaaa => build_aaaa(query, q.qend, derive_overlay_v6(*ip)),
                Some(_) => build_status(query, q.qend, 0), // AAAA off → NODATA
                None => build_status(query, q.qend, 3),    // NXDOMAIN
            });
        }

        // Bare single label (search-domain style): answer only if it's a known
        // node; otherwise fall through to upstream (might be a real LAN host).
        if !q.qname.contains('.') && !q.qname.is_empty() {
            let names = cfg.names.read().await;
            if let Some(ip) = names.get(&q.qname) {
                return Some(if q.qtype == 1 {
                    build_a(query, q.qend, *ip)
                } else if cfg.answer_aaaa {
                    build_aaaa(query, q.qend, derive_overlay_v6(*ip))
                } else {
                    build_status(query, q.qend, 0) // AAAA off → NODATA
                });
            }
        }
    }
    forward_upstream(query, cfg.upstream).await
}

/// Parse the header + first question. `None` on a malformed / compressed
/// question (questions never use name compression).
fn parse_question(msg: &[u8]) -> Option<Question> {
    if msg.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([msg[4], msg[5]]);
    if qdcount < 1 {
        return None;
    }
    let mut pos = 12usize;
    let mut labels: Vec<String> = Vec::new();
    loop {
        let len = *msg.get(pos)? as usize;
        if len == 0 {
            pos += 1;
            break;
        }
        if len & 0xC0 != 0 {
            return None; // pointer/compression not valid in a question
        }
        pos += 1;
        let end = pos.checked_add(len)?;
        let label = msg.get(pos..end)?;
        labels.push(std::str::from_utf8(label).ok()?.to_ascii_lowercase());
        pos = end;
    }
    let qtype = u16::from_be_bytes([*msg.get(pos)?, *msg.get(pos + 1)?]);
    let qend = pos.checked_add(4)?; // qtype(2) + qclass(2)
    if qend > msg.len() {
        return None;
    }
    Some(Question {
        qname: labels.join("."),
        qtype,
        qend,
    })
}

/// Response header + echoed question, `ancount` answers, `rcode` status.
fn resp_header_and_question(query: &[u8], qend: usize, ancount: u16, rcode: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(qend + 16);
    out.extend_from_slice(&query[0..2]); // ID
    out.push(query[2] | 0x84); // QR=1, AA=1 (opcode + RD preserved)
    out.push(0x80 | (rcode & 0x0F)); // RA=1 + RCODE
    out.extend_from_slice(&[0, 1]); // QDCOUNT = 1
    out.extend_from_slice(&ancount.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]); // NSCOUNT + ARCOUNT
    out.extend_from_slice(&query[12..qend]); // the question, verbatim
    out
}

/// Positive `A` answer (name-compression pointer back to the question).
fn build_a(query: &[u8], qend: usize, ip: Ipv4Addr) -> Vec<u8> {
    let mut out = resp_header_and_question(query, qend, 1, 0);
    out.extend_from_slice(&[0xC0, 0x0C]); // NAME → question at offset 12
    out.extend_from_slice(&[0, 1]); // TYPE A
    out.extend_from_slice(&[0, 1]); // CLASS IN
    out.extend_from_slice(&[0, 0, 0, 60]); // TTL 60s
    out.extend_from_slice(&[0, 4]); // RDLENGTH
    out.extend_from_slice(&ip.octets());
    out
}

/// Positive `AAAA` answer — the node's derived overlay IPv6 (same shape as
/// [`build_a`], TYPE 28 / RDLENGTH 16).
fn build_aaaa(query: &[u8], qend: usize, ip: std::net::Ipv6Addr) -> Vec<u8> {
    let mut out = resp_header_and_question(query, qend, 1, 0);
    out.extend_from_slice(&[0xC0, 0x0C]); // NAME → question at offset 12
    out.extend_from_slice(&[0, 28]); // TYPE AAAA
    out.extend_from_slice(&[0, 1]); // CLASS IN
    out.extend_from_slice(&[0, 0, 0, 60]); // TTL 60s
    out.extend_from_slice(&[0, 16]); // RDLENGTH
    out.extend_from_slice(&ip.octets());
    out
}

/// Answer with no records — `rcode` 0 = NODATA (name exists, no A of this type),
/// 3 = NXDOMAIN.
fn build_status(query: &[u8], qend: usize, rcode: u8) -> Vec<u8> {
    resp_header_and_question(query, qend, 0, rcode)
}

/// Relay a non-overlay query to the upstream resolver and return its reply.
/// 3 s timeout so a dead upstream can't wedge the per-query task.
async fn forward_upstream(query: &[u8], upstream: SocketAddr) -> Option<Vec<u8>> {
    let sock = UdpSocket::bind(upstream::asked_from(upstream)).await.ok()?;
    sock.send_to(query, upstream).await.ok()?;
    let mut buf = vec![0u8; 1500];
    let n = tokio::time::timeout(Duration::from_secs(3), sock.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    buf.truncate(n);
    debug!(bytes = n, %upstream, "magicdns: relayed upstream reply");
    Some(buf)
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-OS split-DNS config
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(all(test, target_os = "windows"))]
mod hosted_rules;

/// #5223 — our rules in Windows' store, read before a purge.
#[cfg(any(target_os = "windows", test))]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(super) mod ours;

/// The DEFAULT overlay NIC name (matches `tun.rs`) — the Linux fallback when
/// the caller can't name its link. W2: multi-org hosts run one resolver PER
/// ORG on that org's own TUN link (`roomler0`, `roomler0-<hex>`, …), and
/// `resolvectl dns/domain <link> …` REPLACES the link's settings — so every
/// org steering the hard-coded `roomler0` meant the second org overwrote the
/// first, and either guard's Drop reverted BOTH zones. Callers now pass
/// their own link name; the Windows path is unaffected (NRPT rules are
/// keyed per namespace, not per interface).
#[cfg(target_os = "linux")]
const DNS_IF_NAME: &str = "roomler0";

/// RAII guard for the per-OS DNS config — points `<magic_domain>` queries at our
/// resolver (Windows NRPT / Linux systemd-resolved routing domain). `Drop`
/// reverts it. Best-effort: a failure just means MagicDNS isn't wired into the
/// OS on that host (the resolver still runs).
pub struct DnsOsGuard {
    magic_domain: String,
    /// FR-97 P1c — the macOS utun this guard configured (owned so Drop reverts
    /// exactly what setup touched — never a sibling org's link). Linux has it in
    /// `zone`; unused on Windows.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    link: String,
    active: bool,
    /// FR-97 P3h — the steer took, but the host's own resolver never asks it
    /// ([`resolver_bypass`]); where it asks instead. Linux only.
    bypassed: Option<String>,
    /// #5363 — what is wanted on that link, and looked after, while it is active.
    #[cfg(target_os = "linux")]
    zone: Option<link::Zone>,
}

impl DnsOsGuard {
    /// S2 — did the OS split-DNS steer actually take? (Rendered in the
    /// desktop's DNS section + `roomler status`.)
    pub fn active(&self) -> bool {
        self.active
    }

    /// FR-97 P3h — set when the steer took but the host's resolver bypasses
    /// it (rendered beside [`Self::active`]).
    pub fn bypassed(&self) -> Option<&str> {
        self.bypassed.as_deref()
    }

    /// #5363 — whether that changed since the last call.
    fn moved(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.zone.as_ref().is_some_and(link::Zone::moved);
        #[cfg(not(target_os = "linux"))]
        false
    }
}

/// Route `magic_domain` queries to our `resolver` at the OS level. Returns a
/// guard that reverts on `Drop`. `link` is the caller's OWN overlay link name
/// (`TunIo::os_name()`), load-bearing on multi-org Linux hosts (see
/// [`DNS_IF_NAME`]); `None` falls back to the single-org default.
///
/// #5308 — only macOS is told the port. Windows' rules and resolved's links
/// are given an address, and there the resolver is always on 53.
///
/// An error where nothing has happened, and why ([`Step::is_due`]): a purge or a DNS
/// change of the start before is still running ([`changes_wait`]), or on Windows the
/// program was not started. The caller makes it later.
///
/// On Linux an exit's catch-all ([`steer_default_dns`]) is a setting of the same link,
/// and stays beside the zone (`link`).
pub(crate) async fn configure_os(
    resolver: SocketAddrV4,
    magic_domain: &str,
    link: Option<&str>,
) -> Result<DnsOsGuard, Step> {
    #[cfg(target_os = "linux")]
    let link_owned = link.unwrap_or(DNS_IF_NAME).to_string();
    #[cfg(not(target_os = "linux"))]
    let link_owned = link.unwrap_or_default().to_string();
    #[cfg(target_os = "linux")]
    let (set, zone) = link::steer_zone(&link_owned, *resolver.ip(), magic_domain).await;
    #[cfg(not(target_os = "linux"))]
    let set = setup_os(resolver, magic_domain, &link_owned).await;
    if set.is_due() {
        return Err(set);
    }
    let active = set == Step::Done;
    if active {
        info!(%resolver, domain = %magic_domain, link = %link_owned, "magicdns: OS split-DNS configured");
    }
    // FR-97 P3h — a steer that took is not yet a steer anyone asks.
    let bypassed = if active { os_resolver_bypass() } else { None };
    if let Some(why) = &bypassed {
        warn!(
            domain = %magic_domain,
            "magicdns: the OS steer is in place, but this host's resolver bypasses it ({why}); \
             names resolve only if that resolver forwards the domain"
        );
    }
    Ok(DnsOsGuard {
        magic_domain: magic_domain.to_string(),
        link: link_owned,
        active,
        bypassed,
        #[cfg(target_os = "linux")]
        zone,
    })
}

/// The steer of a runtime's zone ([`configure_os`]): made once, and until then tried
/// again. `Drop` reverts it.
#[derive(Default)]
pub(crate) struct ZoneSteer {
    guard: Option<DnsOsGuard>,
    /// The last try's program does not start, whoever has its file.
    cannot_start: bool,
    again: crate::start::Again,
}

impl ZoneSteer {
    /// Make it. Returns whether that has been done, whatever came of it.
    pub(crate) async fn make(
        &mut self,
        resolver: SocketAddrV4,
        magic_domain: &str,
        link: Option<&str>,
    ) -> bool {
        match configure_os(resolver, magic_domain, link).await {
            Ok(guard) => {
                self.guard = Some(guard);
                self.again.over();
                true
            }
            Err(why) => {
                self.cannot_start = why == Step::CannotStart;
                // Beside a purge it has no time to wait: the loop hears its end.
                if !changes_wait() {
                    let now = std::time::Instant::now();
                    self.again.not_started(now, why.dns_waits());
                }
                if self.again.first() {
                    info!(%magic_domain, "magicdns: the OS steer is still to be made; it is tried again");
                }
                false
            }
        }
    }

    /// Whether a try is to be made now.
    pub(crate) fn is_due(&self) -> bool {
        self.guard.is_none() && self.again.due(std::time::Instant::now()) && !changes_wait()
    }

    /// Whether it is on its way: not made yet, and nothing says that it cannot be.
    pub(crate) fn is_put_off(&self) -> bool {
        self.guard.is_none() && !self.cannot_start
    }

    pub(crate) fn active(&self) -> bool {
        self.guard.as_ref().is_some_and(DnsOsGuard::active)
    }

    pub(crate) fn bypassed(&self) -> Option<&str> {
        self.guard.as_ref()?.bypassed()
    }

    /// #5363 — whether another program took the steer away, or it is back, since the last
    /// call: what the OS does with our names is another thing now.
    pub(crate) fn moved(&self) -> bool {
        self.guard.as_ref().is_some_and(DnsOsGuard::moved)
    }
}

/// FR-97 P3h — does a Linux host's own resolver reach systemd-resolved, where
/// the MagicDNS steer lives? `None` = it does: nsswitch's `hosts` line has
/// `resolve`, or the first `nameserver` in `/etc/resolv.conf` is resolved's
/// stub, `127.0.0.53`. `Some(why)` = the steer is installed and never asked,
/// as on WSL, which writes its own `resolv.conf` naming the Windows host's DNS
/// proxy and whose nsswitch has no `resolve` (the fleet census, 2026-10-19).
/// `resolv_target` is where `/etc/resolv.conf` leads, for the message.
pub fn resolver_bypass(nsswitch: &str, resolv_conf: &str, resolv_target: &str) -> Option<String> {
    let nss_resolve = nsswitch
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("hosts:"))
        .is_some_and(|sources| sources.split_whitespace().any(|w| w == "resolve"));
    if nss_resolve {
        return None;
    }
    let first_nameserver = resolv_conf.lines().find_map(|l| {
        let mut words = l.split_whitespace();
        (words.next() == Some("nameserver"))
            .then(|| words.next())
            .flatten()
    });
    match first_nameserver {
        Some("127.0.0.53") => None,
        Some(ns) => Some(format!(
            "{resolv_target} asks {ns}, and nsswitch has no `resolve`"
        )),
        None => Some(format!(
            "{resolv_target} names no nameserver, and nsswitch has no `resolve`"
        )),
    }
}

/// [`resolver_bypass`] on this host. An unreadable `/etc/resolv.conf` claims
/// nothing: the report says only what it measured.
#[cfg(target_os = "linux")]
fn os_resolver_bypass() -> Option<String> {
    let resolv_conf = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    let nsswitch = std::fs::read_to_string("/etc/nsswitch.conf").unwrap_or_default();
    let target = std::fs::canonicalize("/etc/resolv.conf")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/etc/resolv.conf".into());
    resolver_bypass(&nsswitch, &resolv_conf, &target)
}

/// Windows (NRPT) and macOS (SCDynamicStore) configure the resolver the
/// system's own lookups go through. The split this checks for, between
/// resolved and the file glibc reads, is Linux's.
#[cfg(not(target_os = "linux"))]
fn os_resolver_bypass() -> Option<String> {
    None
}

/// Windows — takes the rules out for a magic domain's namespace.
#[cfg(target_os = "windows")]
fn zone_out(magic_domain: &str) -> String {
    format!(
        "Get-DnsClientNrptRule | Where-Object {{ $_.Namespace -eq '.{magic_domain}' }} | \
         Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue"
    )
}

/// Windows — takes the exit node's catch-all rule out.
#[cfg(target_os = "windows")]
fn catch_all_out() -> String {
    format!(
        "Get-DnsClientNrptRule | Where-Object {{ $_.Comment -eq '{EXIT_DNS_NRPT_TAG}' }} | \
         Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue"
    )
}

#[cfg(target_os = "windows")]
async fn setup_os(resolver: SocketAddrV4, magic_domain: &str, _link: &str) -> Step {
    let resolver_ip = resolver.ip();
    // NRPT split-DNS: only `*.<domain>` queries go to our resolver; everything
    // else stays on the system resolvers. Idempotent-ish — clear a stale rule
    // for this namespace first.
    let ns = format!(".{magic_domain}");
    let cleared = run_cmd(vec![
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        zone_out(magic_domain),
    ])
    .await;
    if cleared.is_due() {
        return cleared;
    }
    run_cmd(vec![
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        format!(
            "Add-DnsClientNrptRule -Namespace '{ns}' -NameServers '{resolver_ip}' -Comment '{ZONE_NRPT_TAG}'"
        ),
    ])
    .await
}

/// systemd-resolved: THIS ORG'S overlay link is pointed at our resolver, with
/// `<domain>` a routing-only domain (`~`), so only it resolves here. Per link on
/// purpose: sibling orgs steer their own links, so N zones coexist (resolvectl
/// REPLACES a link's settings — the shared-link variant made the second org clobber
/// the first). For the same reason the zone's steer and the exit's each write all of
/// what is wanted on the link: whichever comes last, nothing of the other is lost.
///
/// #5363 — what another program takes off it is written again.
#[cfg(target_os = "linux")]
mod link;

/// FR-97 P1c — a supplemental resolver for `<domain>` at our resolver, on the
/// SCDynamicStore (see [`scdns`]). Per utun, so sibling orgs' zones coexist.
#[cfg(target_os = "macos")]
async fn setup_os(resolver: SocketAddrV4, magic_domain: &str, link: &str) -> Step {
    if !scdns::enabled() {
        return Step::Refused;
    }
    let set = scdns::set(
        scdns::split_key(link),
        resolver,
        vec![magic_domain.to_string()],
    );
    done(set.await)
}

/// A change that no program makes.
#[cfg(target_os = "macos")]
fn done(done: bool) -> Step {
    if done { Step::Done } else { Step::Refused }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
async fn setup_os(_resolver: SocketAddrV4, _domain: &str, _link: &str) -> Step {
    Step::Refused
}

impl Drop for DnsOsGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(target_os = "windows")]
        {
            // #5223 — as the daemon stops, this ran inside the runtime's budget
            // and past it: a `powershell` a zone, 3.7 to 4.7 s on two PCs. The
            // exit's own purge removes the rule.
            match take_out(&zone_out(&self.magic_domain)) {
                None => {
                    info!(domain = %self.magic_domain, "magicdns: the exit removes the OS split-DNS rule (#5223)");
                    return;
                }
                Some(Err(e)) => {
                    warn!(
                        domain = %self.magic_domain, %e,
                        "magicdns: the OS split-DNS rule is still to be taken out; this is tried again"
                    );
                    take_out_later(zone_out(&self.magic_domain));
                    return;
                }
                Some(Ok(())) => {}
            }
        }
        #[cfg(target_os = "linux")]
        {
            // Revert exactly the link WE configured — a sibling org's guard
            // must never be able to strip this org's steering (the shared
            // hard-coded link made either teardown revert both zones).
            drop(self.zone.take());
        }
        #[cfg(target_os = "macos")]
        scdns::remove(&scdns::split_key(&self.link));
        info!(domain = %self.magic_domain, "magicdns: OS split-DNS reverted");
    }
}

/// Windows — run the rules' `script` in this thread. `None` once the process ends,
/// which leaves the rules to the exit's purge; an error where the program was not
/// started, so the rule is still there.
#[cfg(target_os = "windows")]
fn take_out(script: &str) -> Option<std::io::Result<()>> {
    let mut powershell = crate::start::system_command("powershell");
    powershell.args(["-NoProfile", "-Command", script]);
    Some(run_change(&mut powershell)?.map(drop))
}

/// Windows — [`take_out`] for a rule whose owner is gone, tried until its program has
/// run or the process ends, on a thread of its own. It counts as a purge in flight, so
/// no DNS change made meanwhile can lose its rule to it. It ends, and says so, at the
/// third error in a row that is no file in use, and at the first one where there is no
/// thread to be had. The exit's purge, or the next start's, has the rule where this
/// never ran.
#[cfg(target_os = "windows")]
fn take_out_later(script: String) {
    const ERRORS: u32 = 3;
    let purges = purges();
    let work = crate::start::for_a_thread(move |own_thread: bool, waits| {
        let mut errors = 0;
        while !purges.has_given_up() {
            let e = match take_out(&script) {
                None => return,
                Some(Ok(_)) => {
                    info!("magicdns: the OS DNS rule that was still there is taken out now");
                    return;
                }
                Some(Err(e)) => e,
            };
            errors = if roomler_no_wait::is_held(&e) {
                0
            } else {
                errors + 1
            };
            if errors == ERRORS || !own_thread {
                warn!(%e, "magicdns: an OS DNS rule of ours stays: what takes it out does not start; the next start looks for it again");
                return;
            }
            waits(Duration::from_secs(1));
        }
    });
    if let Some(work) = work {
        purges.tries_within(Duration::ZERO, work);
    }
}

/// The exit node's catch-all rule is still there as its runtime ends
/// ([`unsteer_default_dns`] was not started): it goes as soon as it can.
pub(crate) fn unsteer_later() {
    #[cfg(target_os = "windows")]
    take_out_later(catch_all_out());
}

/// The purges that every DNS change of this process keeps clear of.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn purges() -> &'static PurgeGate {
    #[cfg(test)]
    if let Ok(theirs) = PURGES.try_with(|p| *p) {
        return theirs;
    }
    &EXIT_DNS_PURGES
}

#[cfg(all(test, any(target_os = "windows", target_os = "linux")))]
tokio::task_local! {
    /// A test's own purges, in place of this process's.
    pub(crate) static PURGES: &'static PurgeGate;
}

/// #3291 — a purge of ours, or a DNS change of the start before, is still running. A
/// DNS change made now is [`Step::NotStarted`], for that one could take its rule out
/// again. [`changes_go_on`] says when it can be made.
pub(crate) fn changes_wait() -> bool {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    return purges().busy();
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    false
}

/// Ends as soon as no DNS change waits any more ([`changes_wait`]).
pub(crate) async fn changes_go_on() {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    purges().idle().await;
}

/// Run an OS command off the reactor and say what became of it; logs stderr.
///
/// #3291 — every DNS change goes through here, and none is made beside an
/// exit-DNS purge that is still running ([`purge_exit_dns_within`]): a purge
/// that ended after a steer would delete the steer. It is not started then, and
/// nobody waits here: the overlay's loop is among the callers.
///
/// #5223 — on Windows none starts once the process ends ([`note_stopping`]).
///
/// #5236 — and one that runs then is on the next start's record ([`run_change`]).
#[cfg(target_os = "windows")]
async fn run_cmd(args: Vec<String>) -> Step {
    let purges = purges();
    if purges.busy() {
        return Step::NotStarted;
    }
    crate::start::blocking(move || run_blocking(args, purges))
        .await
        .unwrap_or(Step::Refused)
}

/// `run_cmd` in the caller's own thread: `link` makes its changes one after another
/// under a lock.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn run_blocking(args: Vec<String>, purges: &'static PurgeGate) -> Step {
    use std::sync::atomic::{AtomicBool, Ordering};
    /// The last of these programs did not start. Said once, and once that it is over.
    static DO_NOT_START: AtomicBool = AtomicBool::new(false);
    // Asked here again: one may have begun since.
    if purges.busy() {
        return Step::NotStarted;
    }
    let prog = args[0].clone();
    let mut cmd = crate::start::system_command(&prog);
    cmd.args(&args[1..]);
    #[cfg(target_os = "windows")]
    let Some(ran) = run_change(&mut cmd) else {
        return Step::Refused;
    };
    #[cfg(not(target_os = "windows"))]
    let ran = crate::start::output_kept(&mut cmd);
    if ran.is_ok() && DO_NOT_START.swap(false, Ordering::SeqCst) {
        info!(%prog, "magicdns: the OS-config command starts again");
    }
    match ran {
        Ok(o) if o.status.success() => Step::Done,
        Ok(o) => {
            warn!(%prog, stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "magicdns: OS-config command failed");
            Step::Refused
        }
        Err(e) => {
            if !DO_NOT_START.swap(true, Ordering::SeqCst) {
                warn!(%prog, %e, "magicdns: OS-config command spawn failed");
            }
            not_started(&e)
        }
    }
}

/// What a DNS change is whose program did not start with `e`.
#[cfg(target_os = "windows")]
fn not_started(e: &std::io::Error) -> Step {
    if roomler_no_wait::is_held(e) {
        Step::NotStarted
    } else {
        Step::CannotStart
    }
}

/// A host without that program, today and tomorrow.
#[cfg(target_os = "linux")]
fn not_started(_e: &std::io::Error) -> Step {
    Step::Refused
}

/// #5236 — [`Command::output`] for a change of Windows' DNS rules, with its
/// program on the next start's record while it runs, as an exit's purge is: this
/// process can end first, and a program that ended late would then delete the rule
/// the next start sets. An entry whose program has ended says nothing, and goes
/// with the next one written or at the next start. Started as [`crate::start`]
/// says. `None` once the process ends (#5223): nothing is started then.
///
/// [`Command::output`]: std::process::Command::output
#[cfg(target_os = "windows")]
fn run_change(cmd: &mut std::process::Command) -> Option<std::io::Result<std::process::Output>> {
    use std::process::Stdio;
    #[cfg(test)]
    if let Some(answer) = crate::start::stand_in(cmd) {
        return Some(answer);
    }
    let _running = ours::CHANGES.begin()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match crate::start::spawn_kept(cmd) {
        Ok(child) => child,
        Err(e) => return Some(Err(e)),
    };
    handoff::record_change(&child);
    // The stop can have begun since this one was let through, and have read the
    // record before its entry was on it.
    if ours::CHANGES.stopping() {
        purge_behind_running_changes();
    }
    Some(child.wait_with_output())
}

/// #5236 — a purge of its own, as this process ends, for what a DNS change adds whose
/// program still runs: one of this process's, or of the start before that this one
/// still waits for. Every look and purge of the exit can come before that rule, and
/// after a plain stop, a removed device or an uninstall no start comes to look again.
/// The exit node's catch-all would name an address that is gone, across reboots.
///
/// The `powershell` itself waits for those programs, so no exit takes longer, and it
/// lives on where the service host ends this process. On the next start's record as
/// every purge: that start waits for it. If it cannot be put there it is ended again,
/// for it would take that start's rules out. Returns the pids it waits for, none where
/// it does not run. Where no such program does, nothing is started.
///
/// ⚠️ Only once no DNS change of this process starts any more ([`note_stopping`]). No
/// log line: a watchdog's exit comes here too.
#[cfg(target_os = "windows")]
fn purge_behind_running_changes() -> Vec<u32> {
    let changes: Vec<_> = handoff::live().into_iter().map(|(e, _)| e).collect();
    let Some((pids, wait)) = handoff::wait_script(&changes, handoff::now()) else {
        return Vec::new();
    };
    let script = format!("{wait}{}", ours::purge_script());
    // One start's time and no longer: the rest of the stop begins behind this.
    match spawn_powershell(&script, roomler_no_wait::Deadline::for_a_start()) {
        Ok(child) if handoff::hand_over(&child) => pids,
        Ok(mut child) => {
            let _ = child.kill();
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// P5 S4b — exit-node DNS steering (catch-all "." → the exit's egress)
// ─────────────────────────────────────────────────────────────────────────────
//
// While an exit node carries this host's default egress, steer the DEFAULT ("."
// catch-all) DNS namespace so every non-overlay query resolves through the exit
// (no DNS leak to the local ISP resolver). Two shapes, one goal:
//   • MagicDNS ON  → point "." at the LOCAL resolver (`self_v4`). It already
//     forwards non-overlay queries to `nameservers`; that forward is captured by
//     the split-default → egresses via the exit → resolves from the exit's
//     vantage. The P2 suffix rule stays intact (more specific → overlay names
//     still resolve locally). Linux just ADDS `~.`; Windows adds a `.`-root rule.
//   • MagicDNS OFF → no local resolver, so point "." DIRECTLY at `nameservers[0]`
//     (or 1.1.1.1). The query to that public resolver is itself captured by the
//     split-default and egresses via the exit. No overlay names to preserve.
// systemd-resolved routes a public name to the BEST-MATCHING routing domain
// (most labels); an explicit `~.` on roomler0 is a match, so it wins over the
// physical link's `DefaultRoute=yes` (which is only the no-match fallback) — no
// physical-link demotion needed.

use crate::start::Step;
#[cfg(target_os = "windows")]
use ours::{EXIT_DNS_NRPT_TAG, ZONE_NRPT_TAG};

/// Steer the default ("." catch-all) namespace at `target`. `magic_domain`:
/// `Some` = MagicDNS on (keep the P2 suffix split, just add `~.`); `None` =
/// MagicDNS off (point roomler0's own DNS at `target`). Best-effort: anything but
/// [`Step::Done`] shows as `dns_steered=false`. Reverted
/// by [`unsteer_default_dns`] / [`purge_exit_dns`]. #5308 — as in
/// [`configure_os`], only macOS is told `target`'s port.
///
/// `_runtime`: on Linux the steer is looked after for as long as the caller has it.
#[cfg(target_os = "windows")]
pub(crate) async fn steer_default_dns(
    target: SocketAddrV4,
    _magic_domain: Option<&str>,
    _runtime: &Arc<()>,
) -> Step {
    let target = target.ip();
    // Idempotent: drop any stale roomler catch-all (tag-scoped) then add ours.
    // The `.`-root namespace is NRPT's catch-all; the P2 `.<domain>` rule is more
    // specific and still wins for overlay names.
    let cleared = unsteer_default_dns().await;
    if cleared.is_due() {
        return cleared;
    }
    run_cmd(vec![
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        format!(
            "Add-DnsClientNrptRule -Namespace '.' -NameServers '{target}' -Comment '{EXIT_DNS_NRPT_TAG}'"
        ),
    ])
    .await
}

#[cfg(target_os = "linux")]
pub(crate) async fn steer_default_dns(
    target: SocketAddrV4,
    magic_domain: Option<&str>,
    runtime: &Arc<()>,
) -> Step {
    // MagicDNS on: `target` is the local resolver. `~.` routes ALL names to it (an
    // explicit `~.` is the best-match routing domain, beating the physical link's
    // DefaultRoute), while `~<domain>` keeps winning for overlay names. The zone's own
    // steer may be still to come, so this one does not build on it.
    //
    // MagicDNS off: no local resolver. roomler0's own DNS is the public upstream and
    // the default route; the query to `target` is captured by the split-default and
    // egresses via the exit.
    link::steer_all(DNS_IF_NAME, *target.ip(), magic_domain, runtime).await
}

/// #5363 — the two lines of the status that name the steers, corrected as it is asked
/// for: on Linux another program can take them off the link. Elsewhere nothing looks,
/// and what was written counts.
pub fn as_they_stand(
    exit: Option<crate::localapi::ExitNodeStatus>,
    zone: Option<crate::localapi::DnsStatus>,
) -> (
    Option<crate::localapi::ExitNodeStatus>,
    Option<crate::localapi::DnsStatus>,
) {
    #[cfg(target_os = "linux")]
    if let Some(why) = link::lost(DNS_IF_NAME) {
        let exit = exit.map(|exit| crate::localapi::ExitNodeStatus {
            dns_steered: false,
            ..exit
        });
        let zone = zone.map(|zone| crate::localapi::DnsStatus {
            os_steer_lost: zone.os_steer_active.then(|| why.to_string()),
            ..zone
        });
        return (exit, zone);
    }
    (exit, zone)
}

/// FR-97 P1c — the catch-all: `SupplementalMatchDomains = [""]` makes our
/// key resolver #1 for every name, while the MagicDNS zone (more specific)
/// keeps its own. Field, a tart Mac: pointed at an unreachable address it
/// stopped `www.apple.com` resolving, and withdrawn it restored it.
///
/// ⚠️ #5308 — this key's address, never its port, is what macOS writes into
/// `/etc/resolv.conf`. So port 53 of our address has to answer beside
/// [`RESOLVER_PORT`] ([`super::dns_hand_over`]).
#[cfg(target_os = "macos")]
pub(crate) async fn steer_default_dns(
    target: SocketAddrV4,
    _magic_domain: Option<&str>,
    _runtime: &Arc<()>,
) -> Step {
    if !scdns::enabled() {
        return Step::Refused;
    }
    let set = scdns::set(scdns::EXIT_KEY.to_string(), target, vec![String::new()]);
    done(set.await)
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub(crate) async fn steer_default_dns(
    _target: SocketAddrV4,
    _magic_domain: Option<&str>,
    _runtime: &Arc<()>,
) -> Step {
    Step::Refused
}

/// Revert [`steer_default_dns`]. On Linux what is left is the P2 suffix-only routing
/// domain where the zone's own steer is there (drops `~.`), else the link is reverted
/// entirely (MagicDNS is off, or that steer was never made). Windows removes the tagged
/// catch-all rule. Best-effort; after a step that [`Step::is_due`] the steer is still
/// there.
#[cfg(target_os = "windows")]
pub(crate) async fn unsteer_default_dns() -> Step {
    run_cmd(vec![
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        catch_all_out(),
    ])
    .await
}

#[cfg(target_os = "linux")]
pub(crate) async fn unsteer_default_dns() -> Step {
    link::unsteer_all(DNS_IF_NAME).await
}

/// FR-97 P1c — withdraw the catch-all; the MagicDNS zone stays.
#[cfg(target_os = "macos")]
pub(crate) async fn unsteer_default_dns() -> Step {
    let removed = tokio::task::spawn_blocking(|| scdns::remove(scdns::EXIT_KEY));
    done(removed.await.unwrap_or(false))
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub(crate) async fn unsteer_default_dns() -> Step {
    Step::Refused
}

/// P5 S4b crash-safety (A2) — synchronously drop the exit-node catch-all steer.
/// Windows: the `.`-root NRPT rule is machine-global and PERSISTS across a crash
/// / reboot, so a stale rule pointing at a dead resolver would blackhole ALL DNS
/// until removed — this is the load-bearing path. Linux: the roomler0 link config
/// is link-scoped and dies with the interface, so `resolvectl revert roomler0` is
/// mostly belt (a harmless no-op when roomler0 is already gone; the P2 suffix
/// config re-applies when the resolver next comes up). Called from the crate-root
/// `purge_exit_routes` at every pre-`process::exit` site AND at boot. Context-free
/// (no `self_v4`/domain in hand) — hence the blanket revert on Linux. No-op off
/// Windows/Linux.
///
/// #3291 — the child's stdio is null: nothing reads its output, and a child left
/// running past [`purge_exit_dns_within`]'s bound must not depend on pipes to a
/// process that may have gone.
///
/// #5223 — on Windows it removes the MagicDNS zones' rules too, and nothing is
/// started where Windows' own store shows no rule of ours.
pub fn purge_exit_dns() {
    // #5363 — a write that is under way ends first: it would come behind the purge.
    #[cfg(target_os = "linux")]
    link::stop(Duration::from_secs(1));
    #[cfg(target_os = "windows")]
    if say_left(exit_dns_left()) == ours::Left::Nothing {
        return;
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let _ = run_exit_dns_purge();
    // macOS (FR-97 P1c): nothing to purge. Every key is a TEMPORARY value of
    // this process's session, so configd removes it when the process ends,
    // whatever the exit — and a new process starts with none of ours.
}

/// #5223 — the process ends: no DNS change of ours starts from here on, one that
/// waits for a purge gives up, and a MagicDNS zone's rule is left to the purge
/// every exit runs. The first thing a stop does (`roomlerd::note_stopping`), and
/// an exit that skips the run loop's stop (`roomlerd::purge_exit_routes`).
///
/// #5236 — where the program of a DNS change still runs, the first call starts a purge
/// of its own that waits for it (`purge_behind_running_changes`). Returns the pids of
/// those programs, for the caller to log where it may.
///
/// Windows only: elsewhere a change is quick, and its link ends with the process. On
/// Linux nothing is written to it from here on (#5363).
///
/// ⚠️ Never undone, as `netstate::note_stopping`: every caller ends the process,
/// and runs [`purge_exit_dns`] or [`purge_exit_dns_before_exit`] first.
pub fn note_stopping() -> Vec<u32> {
    #[cfg(target_os = "windows")]
    {
        let first = ours::CHANGES.stop();
        EXIT_DNS_PURGES.give_up();
        if first {
            return purge_behind_running_changes();
        }
    }
    #[cfg(target_os = "linux")]
    link::stop(Duration::ZERO);
    Vec::new()
}

/// [`purge_exit_dns`]'s child, from its start to its end.
///
/// #5223 — on Windows in the next start's record while it runs, as one handed
/// over: this process can end first (a stop's host ends it after 8 s, a crash),
/// and a late purge would then delete the rule that start sets.
///
/// An error of its start alone.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn run_exit_dns_purge() -> std::io::Result<()> {
    let mut child = spawn_exit_dns_purge(PURGE_ASKS)?;
    #[cfg(target_os = "windows")]
    handoff::hand_over(&child);
    let _ = child.wait();
    Ok(())
}

/// The start's second look for our DNS rules, once the program of a change that an
/// earlier start left has ended ([`adopt_handed_over_purges`]). What it finds goes as at
/// the first look: the program is asked for until it runs or the process ends, and the
/// log says that it is tried again, or that it did not start.
#[cfg(target_os = "windows")]
fn purge_what_a_change_left(own_thread: bool) {
    let ends = || EXIT_DNS_PURGES.has_given_up();
    purge_what_is_left(own_thread, exit_dns_left, run_exit_dns_purge, ends);
}

/// [`purge_what_a_change_left`], with the look, what runs the purge and whether the
/// process ends given.
#[cfg(target_os = "windows")]
fn purge_what_is_left(
    own_thread: bool,
    look: impl FnOnce() -> ours::Left,
    run: impl FnMut() -> std::io::Result<()>,
    ends: impl Fn() -> bool,
) {
    if say_left(look()) != ours::Left::Nothing {
        tries_of_a_purge(own_thread, run, ends);
    }
}

/// How long a purge asks for its program (Windows). The next start looks for our
/// rules again, whatever became of an exit's.
#[cfg(any(target_os = "windows", target_os = "linux"))]
const PURGE_ASKS: Duration = Duration::from_secs(2);

/// [`run_exit_dns_purge`] at a start, on the thread that is there for it
/// ([`PurgeGate::tries_within`]): it asks for its program until it has it, or the
/// process ends. Every DNS change of this start waits for it and needs that program
/// too, and a stale rule must go. With no `own_thread` it asks once, in the start.
#[cfg(target_os = "windows")]
fn run_a_starts_purge(own_thread: bool) {
    let ends = || EXIT_DNS_PURGES.has_given_up();
    tries_of_a_purge(own_thread, run_exit_dns_purge, ends);
}

/// [`run_a_starts_purge`], with what runs it and whether the process ends given.
#[cfg(target_os = "windows")]
fn tries_of_a_purge(
    own_thread: bool,
    run: impl FnMut() -> std::io::Result<()>,
    ends: impl Fn() -> bool,
) {
    let mut said = false;
    let ran = crate::start::until_it_runs(
        run,
        || !own_thread || ends(),
        |e| {
            said = true;
            warn!(%e, "dns: the purge of our DNS rules has not started, it is tried again");
        },
    );
    match ran {
        Ok(()) if said => info!("dns: the purge of our DNS rules has run now"),
        Err(e) if !own_thread || !roomler_no_wait::is_held(&e) => {
            warn!(%e, "dns: the purge of our DNS rules does not start");
        }
        _ => {}
    }
}

/// #5223 — what is there of ours, by Windows' own store.
#[cfg(target_os = "windows")]
fn exit_dns_left() -> ours::Left {
    ours::CHANGES.left(super::dns_probe::nrpt::whole_stores)
}

/// #5223 — say what the look found. Never on a watchdog's way out
/// ([`purge_exit_dns_before_exit`] with `say_look` false): a line can wait for
/// whatever reads stdout, which may be what stalled the process.
#[cfg(target_os = "windows")]
fn say_left(left: ours::Left) -> ours::Left {
    match &left {
        ours::Left::Unsure(why) => {
            info!(
                "dns: whether a rule of ours is stored is not sure ({why}); the purge runs (#5223)"
            )
        }
        left => info!(
            ?left,
            "dns: Windows' stored rules looked at for ours (#5223)"
        ),
    }
    left
}

/// #3440 — the purge's child, with null stdio (#3291). An error when it cannot
/// be started, which [`purge_exit_dns`] has always ignored. `asks`: for how long
/// it asks for its program.
#[cfg(target_os = "windows")]
fn spawn_exit_dns_purge(asks: Duration) -> std::io::Result<std::process::Child> {
    spawn_powershell(
        &ours::purge_script(),
        roomler_no_wait::Deadline::after(asks),
    )
}

/// The same on Linux: the link reverted.
#[cfg(target_os = "linux")]
fn spawn_exit_dns_purge(_asks: Duration) -> std::io::Result<std::process::Child> {
    let mut cmd = crate::start::system_command("resolvectl");
    unread(cmd.args(["revert", DNS_IF_NAME])).spawn()
}

/// `script` in a `powershell` whose start is as [`crate::start`] says, asking for
/// the program until `until`.
#[cfg(target_os = "windows")]
fn spawn_powershell(
    script: &str,
    until: roomler_no_wait::Deadline,
) -> std::io::Result<std::process::Child> {
    let mut cmd = crate::start::system_command("powershell");
    roomler_no_wait::spawn_kept(unread(cmd.args(["-NoProfile", "-Command", script])), until)
}

/// `cmd` with null stdio: it may outlive this process (#3291).
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn unread(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
}

/// #3291 — [`purge_exit_dns`] for a start, which waits for it for at most
/// `wait`. Returns whether the purge ended within it.
///
/// On Windows the purge is a `powershell` child, and its cmdlets go through
/// WMI. Both run at Normal priority, so a host kept busy by higher-priority work
/// holds the purge for as long as the load lasts. A start that waited for it
/// stayed offline that whole time, minutes on a starved 4-vCPU guest.
///
/// Past `wait` the caller goes on and the purge keeps running on a thread of
/// its own until it ends, however long that takes: a stale `.`-root rule still
/// goes. Until then no DNS change made through [`run_cmd`] begins, so a
/// late purge can never delete a steer made after it began.
///
/// #5223 — on Windows a start with no rule of ours there starts nothing, and one
/// with the MagicDNS zones' rules alone does not wait for their purge: `true`.
pub fn purge_exit_dns_within(wait: Duration) -> bool {
    #[cfg(target_os = "windows")]
    {
        let left = say_left(exit_dns_left());
        let Some(wait) = left.wait(wait) else {
            return true;
        };
        EXIT_DNS_PURGES.tries_within(wait, run_a_starts_purge) || left == ours::Left::Zones
    }
    #[cfg(target_os = "linux")]
    {
        EXIT_DNS_PURGES.run_within(wait, || {
            let _ = run_exit_dns_purge();
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = wait;
        purge_exit_dns();
        true
    }
}

/// #3440 — [`purge_exit_dns`] for an exit a replacement follows (a watchdog's,
/// an update's, a requested restart's), which waits for it for at most `wait`.
/// Returns `false` when it handed a purge that is still running to the next
/// start, and `true` once the purge has ended.
///
/// #5223 — with the MagicDNS zones' rules alone to remove it does not wait at
/// all: the next start sets those again, after this purge has ended.
///
/// A stalled worker exits so that a healthy one replaces it. While that exit
/// waited for a starved purge with no bound, the supervisor could not start
/// the replacement, and the host stayed offline for as long as the load lasted.
///
/// On Windows a purge still running at the bound is left running, never
/// killed, and recorded where only SYSTEM and Administrators may write
/// ([`handoff`]). The next start counts it in flight until it ends
/// ([`adopt_handed_over_purges`]), so none of that start's DNS changes can come
/// before it, and it cannot delete a steer that start makes. If nothing comes
/// back on the host, it still runs to its end. If the record cannot be written,
/// the exit waits for the purge with no bound, as before: the bound is only
/// safe with the handoff.
///
/// Linux waits as before. A daemon outside systemd (a container, a hand run)
/// would leave `resolvectl revert` running beside its replacement's steer, and
/// the link config dies with `roomler0` anyway.
///
/// `say_look` (#5223) — whether the log says what the look at Windows' store
/// found, as a start's does. Never on a watchdog's way out ([`say_left`]).
pub fn purge_exit_dns_before_exit(wait: Duration, say_look: bool) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut left = exit_dns_left();
        if say_look {
            left = say_left(left);
        }
        let Some(wait) = left.wait(wait) else {
            return true;
        };
        let from = std::time::Instant::now();
        let Ok(mut child) = spawn_exit_dns_purge(wait.min(PURGE_ASKS)) else {
            return true;
        };
        if handoff::ended_within(&child, wait.saturating_sub(from.elapsed())) {
            return true;
        }
        if handoff::hand_over(&child) {
            return false;
        }
        let _ = child.wait();
        true
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (wait, say_look);
        purge_exit_dns();
        true
    }
}

/// #3440 — at a start, before its own purge: count the purges an earlier exit
/// handed over ([`purge_exit_dns_before_exit`]) in flight until their
/// processes end, so every DNS change this start makes waits for them as it
/// waits for its own. Returns their pids.
///
/// #5236 — a DNS change that outlived its process counts as well, until
/// [`handoff::CHANGE_WAIT`] after its program began. It may have added a rule after
/// this start's own look at the store, one that nothing of this start knows of. So
/// once it has ended, `purge_what_a_change_left` looks again. That is still in flight: every
/// DNS change of this start comes after it, so it can only find what an earlier start
/// left. A stop in between does not call it off for as long as this process lives:
/// the exit's own look may have come too early as well, and a purge started here is
/// on the next start's record too. Once the process has ended nobody waits and
/// nobody looks, but the program stays on the record for the next start.
///
/// An entry whose process has ended, or whose pid now names a process created
/// at another time, is dropped from the record. The live ones stay in it, so an
/// exit of this process before they end hands them over again.
pub fn adopt_handed_over_purges() -> Vec<u32> {
    #[cfg(target_os = "windows")]
    {
        handoff::adopt()
            .into_iter()
            .map(|(entry, process)| {
                EXIT_DNS_PURGES.tries_within(Duration::ZERO, move |own_thread| {
                    handoff::see_out(entry, &process, || purge_what_a_change_left(own_thread));
                });
                entry.pid
            })
            .collect()
    }
    #[cfg(not(target_os = "windows"))]
    Vec::new()
}

/// #3440 — the purges an exit left running, for the next start to wait for, and
/// the DNS changes that still ran as their process ended (#5236).
///
/// Each entry names a process by its pid and its creation time, which together
/// tell it from a later process that reuses the pid. The record lives beside
/// the host ledger, below `HKLM\SOFTWARE`, which only SYSTEM and Administrators
/// may write (`host_ledger::store`). A record anyone else could plant would let
/// them hold the SYSTEM daemon's DNS changes for as long as a process of
/// theirs runs.
#[cfg(target_os = "windows")]
mod handoff {
    use std::os::windows::io::AsRawHandle;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::{
        CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    use super::super::host_ledger::store;

    /// The record's value name, beside the ledger's.
    const VALUE: &str = "ExitDnsPurge";
    /// More purges left running at once than this is not one host's exits.
    const MAX_ENTRIES: usize = 16;
    /// #5236 — how long after its program began a start's DNS changes still wait for
    /// one of the start before. Unloaded it ends within 3 s. On a guest under full
    /// load a purge took 45 s (#3440) and 158.68 s (#3291), and both ended with the
    /// load, so neither is a ceiling. The bound is a choice, not a measured one: how
    /// long this start's names may go unresolved for such a program. The overlay
    /// itself does not wait. Without a bound a program that never ends would keep them
    /// so for as long as it is there, a restart of the daemon included.
    pub(super) const CHANGE_WAIT: Duration = Duration::from_secs(120);

    #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Entry {
        pub(super) pid: u32,
        /// In 100 ns units since 1601, as `GetProcessTimes` gives it.
        pub(super) created: u64,
        /// #5236 — a DNS change's program. Left out for a purge's, whose entry stays
        /// as it was; an earlier version reads past it and waits as for a purge.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub(super) change: bool,
    }

    impl Entry {
        /// How long a start still waits for it, `now` as [`Self::created`]. A purge is
        /// waited for to its end. A change's time counts from its program's birth, so
        /// one that hangs costs [`CHANGE_WAIT`] once and not at every start. A clock set
        /// forward since makes the wait shorter, and one set back never longer than that.
        fn bound(&self, now: u64) -> Option<Duration> {
            let age = Duration::from_nanos(now.saturating_sub(self.created).saturating_mul(100));
            self.change.then(|| CHANGE_WAIT.saturating_sub(age))
        }
    }

    /// The time of day in [`Entry::created`]'s units.
    pub(super) fn now() -> u64 {
        const UNIX_EPOCH_HERE: u64 = 116_444_736_000_000_000;
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        UNIX_EPOCH_HERE + u64::try_from(since.as_nanos() / 100).unwrap_or_default()
    }

    /// Held from a read of the record to its write: two organisations' DNS changes
    /// start at the same moment (#5236).
    ///
    /// ⚠️ No log line below it: a watchdog's exit takes it, and must not wait for
    /// whatever reads stdout.
    static RECORD: Mutex<()> = Mutex::new(());

    fn record() -> MutexGuard<'static, ()> {
        RECORD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `wait` for a call that takes milliseconds: one below INFINITE at most,
    /// which would never return.
    fn millis(wait: Duration) -> u32 {
        u32::try_from(wait.as_millis()).map_or(INFINITE - 1, |ms| ms.min(INFINITE - 1))
    }

    /// A process handle opened here, closed when dropped.
    pub(super) struct Process(HANDLE);

    // SAFETY: a process handle may be waited on and closed from any thread.
    unsafe impl Send for Process {}

    impl Process {
        /// Until the process ends, or for `bound` at most: false where that came
        /// first.
        fn wait(&self, bound: Option<Duration>) -> bool {
            // SAFETY: a live handle opened with SYNCHRONIZE.
            unsafe { WaitForSingleObject(self.0, bound.map_or(INFINITE, millis)) != WAIT_TIMEOUT }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle opened in `open_running`, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// When the process behind `handle` was created.
    fn created(handle: HANDLE) -> Option<u64> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: a live handle with query rights; four valid out-params.
        let ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
                != 0;
        ok.then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    /// `entry`'s process, if it still runs and was created when the entry says.
    /// A process that ended stays openable while anything holds a handle to
    /// it, so a dead one must not read as the live one.
    pub(super) fn open_running(entry: Entry) -> Option<Process> {
        // 0 is the idle process and 4 the kernel's; neither is a purge.
        if entry.pid <= 4 {
            return None;
        }
        // SAFETY: a plain open; `Process` closes the handle.
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                entry.pid,
            )
        };
        if handle.is_null() {
            return None;
        }
        let process = Process(handle);
        // SAFETY: a live handle opened with SYNCHRONIZE; a 0 ms wait only asks.
        let running = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
        (running && created(handle) == Some(entry.created)).then_some(process)
    }

    /// Whether `child` ended within `wait`.
    pub(super) fn ended_within(child: &std::process::Child, wait: Duration) -> bool {
        // SAFETY: the child's own handle, live while `child` is.
        unsafe {
            WaitForSingleObject(child.as_raw_handle() as HANDLE, millis(wait)) == WAIT_OBJECT_0
        }
    }

    /// Record `child`, a purge, with the entries still running. Whether it was
    /// written.
    pub(super) fn hand_over(child: &std::process::Child) -> bool {
        write_down(child, false)
    }

    /// #5236 — [`hand_over`] for a DNS change's program.
    pub(super) fn record_change(child: &std::process::Child) -> bool {
        write_down(child, true)
    }

    fn write_down(child: &std::process::Child, change: bool) -> bool {
        let Some(created) = created(child.as_raw_handle() as HANDLE) else {
            return false;
        };
        let own = Entry {
            pid: child.id(),
            created,
            change,
        };
        let _record = record();
        let still = live().into_iter().map(|(e, _)| e).collect();
        store_entries(&with(still, own))
    }

    /// The entries still running, each with a handle. They stay in the record, and
    /// the others go.
    pub(super) fn adopt() -> Vec<(Entry, Process)> {
        let _record = record();
        let live = live();
        store_entries(&live.iter().map(|(e, _)| *e).collect::<Vec<_>>());
        live
    }

    /// #5236 — wait for `entry`'s program, for as long as [`Entry::bound`] says and no
    /// caller. `look` then sees to what it left, if it was a DNS change's.
    ///
    /// ⚠️ Not where the bound came first: this start's own DNS changes go on then, and
    /// a purge beside them would take their rules out.
    pub(super) fn see_out(entry: Entry, process: &Process, look: impl FnOnce()) {
        if !process.wait(entry.bound(now())) {
            tracing::warn!(
                pid = entry.pid,
                "dns: a DNS change of the start before has not ended; this start's go on \
                 without it (#5236)"
            );
        } else if entry.change {
            look();
        }
    }

    /// #5236 — the start of a purge's script that waits for the DNS changes' programs
    /// among `entries`, and their pids. `None` where there is none to wait for.
    ///
    /// Each is known by its pid and its creation time, as in the record, and all are
    /// waited for together until the youngest is [`CHANGE_WAIT`] old. The next start
    /// waits as long for the programs themselves, so what this adds to its wait is the
    /// time a purge takes. Cmdlets and a [datetime]'s own method alone: PowerShell's
    /// constrained language runs these.
    pub(super) fn wait_script(entries: &[Entry], now: u64) -> Option<(Vec<u32>, String)> {
        let waits: Vec<(&Entry, Duration)> = entries
            .iter()
            .filter_map(|e| Some((e, e.bound(now)?)))
            .filter(|(_, left)| !left.is_zero())
            .collect();
        let secs = waits.iter().map(|(_, left)| *left).max()?;
        let secs = secs.as_millis().div_ceil(1000);
        let pids: Vec<u32> = waits.iter().map(|(e, _)| e.pid).collect();
        let list = |each: &dyn Fn(&Entry) -> String| {
            let all: Vec<String> = waits.iter().map(|(e, _)| each(e)).collect();
            all.join(",")
        };
        let script = format!(
            "$born = @({}); $late = @(Get-Process -Id {} -ErrorAction SilentlyContinue | \
             Where-Object {{ $born -contains \
               ([string]$_.Id + ' ' + $_.StartTime.ToFileTimeUtc()) }}); \
             if ($late) {{ Wait-Process -InputObject $late -Timeout {secs} \
               -ErrorAction SilentlyContinue }}; ",
            list(&|e| format!("'{} {}'", e.pid, e.created)),
            list(&|e| e.pid.to_string()),
        );
        Some((pids, script))
    }

    /// The entries to record: those still running, then `own`, the newest
    /// [`MAX_ENTRIES`] of them.
    fn with(mut entries: Vec<Entry>, own: Entry) -> Vec<Entry> {
        entries.push(own);
        let start = entries.len().saturating_sub(MAX_ENTRIES);
        entries.split_off(start)
    }

    /// The record's entries whose processes still run, each with a handle.
    pub(super) fn live() -> Vec<(Entry, Process)> {
        parse(store::read_value(VALUE).as_deref())
            .into_iter()
            .filter_map(|e| open_running(e).map(|p| (e, p)))
            .collect()
    }

    /// Write `entries` as the record, or remove it when there are none.
    pub(super) fn store_entries(entries: &[Entry]) -> bool {
        if entries.is_empty() {
            store::remove_value(VALUE);
            return true;
        }
        serde_json::to_string(entries).is_ok_and(|body| store::write_value(VALUE, &body))
    }

    /// The record's entries; none for an absent or unreadable one.
    pub(super) fn parse(body: Option<&[u8]>) -> Vec<Entry> {
        body.and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_default()
    }

    #[cfg(test)]
    mod tests {
        use super::super::PurgeGate;
        use super::*;
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;

        /// A child that runs for about `secs` seconds and asks for nothing.
        fn sleeper(secs: u32) -> Child {
            Command::new("ping")
                .args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("ping starts")
        }

        fn entry_of(child: &Child) -> Entry {
            Entry {
                pid: child.id(),
                created: created(child.as_raw_handle() as HANDLE).expect("its creation time"),
                change: false,
            }
        }

        #[test]
        fn a_record_reads_back_and_a_bad_one_reads_as_none() {
            let entries = vec![
                Entry {
                    pid: 4242,
                    created: 133_000_000_000_000_000,
                    change: false,
                },
                Entry {
                    pid: 7,
                    created: 1,
                    change: true,
                },
            ];
            let body = serde_json::to_vec(&entries).unwrap();
            assert_eq!(parse(Some(&body)), entries);
            assert!(parse(None).is_empty());
            assert!(parse(Some(b"{not json")).is_empty());
        }

        #[test]
        fn a_record_keeps_the_newest_entries_and_its_own_last() {
            let old: Vec<Entry> = (10..10 + MAX_ENTRIES as u32)
                .map(|pid| Entry {
                    pid,
                    created: 1,
                    change: true,
                })
                .collect();
            let own = Entry {
                pid: 99,
                created: 2,
                change: false,
            };
            let kept = with(old.clone(), own);
            assert_eq!(kept.len(), MAX_ENTRIES);
            assert_eq!(
                kept.last(),
                Some(&own),
                "the exit's own purge is always kept"
            );
            assert_eq!(kept[0], old[1], "the oldest entry is the one that goes");
            assert_eq!(with(Vec::new(), own), vec![own]);
        }

        #[test]
        fn a_running_purge_is_known_by_its_pid_and_its_creation_time() {
            let mut child = sleeper(5);
            let entry = entry_of(&child);
            assert!(open_running(entry).is_some(), "the live child, as recorded");
            let reused = Entry {
                created: entry.created + 1,
                ..entry
            };
            assert!(
                open_running(reused).is_none(),
                "the same pid created at another time is another process"
            );
            let _ = child.kill();
            let _ = child.wait();
            // Our `Child` still holds a handle, so the ended process stays openable.
            assert!(
                open_running(entry).is_none(),
                "an ended purge is not running"
            );
            let kernel = Entry {
                pid: 4,
                created: 0,
                change: false,
            };
            assert!(open_running(kernel).is_none());
        }

        #[test]
        fn a_short_purge_ends_within_its_bound_and_a_long_one_does_not() {
            let mut quick = Command::new("cmd")
                .args(["/c", "exit", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("cmd starts");
            assert!(ended_within(&quick, Duration::from_secs(30)));
            let _ = quick.wait();

            let mut slow = sleeper(10);
            let from = Instant::now();
            assert!(!ended_within(&slow, Duration::from_millis(300)));
            assert!(from.elapsed() < Duration::from_secs(5), "the bound held");
            let _ = slow.kill();
            let _ = slow.wait();
        }

        #[test]
        fn an_adopted_purge_holds_the_gate_until_its_process_ends() {
            static GATE: PurgeGate = PurgeGate::new();
            let mut child = sleeper(2);
            let process = open_running(entry_of(&child)).expect("the live child");
            assert!(
                !GATE.run_within(Duration::ZERO, move || assert!(process.wait(None))),
                "adopting it does not wait for it"
            );
            let waited = GATE.wait_idle().expect("the adopted purge is in flight");
            assert!(
                waited >= Duration::from_millis(500),
                "a DNS change waits until the process ends ({waited:?})"
            );
            assert!(
                child.try_wait().expect("try_wait").is_some(),
                "it has ended"
            );
            assert_eq!(GATE.wait_idle(), None, "nothing is left in flight");
        }

        /// #5236 — an earlier version wrote no `change` and knows of none.
        #[test]
        fn an_earlier_version_reads_the_record_and_ours_reads_its() {
            #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
            struct Earlier {
                pid: u32,
                created: u64,
            }
            let purge = Entry {
                pid: 7,
                created: 1,
                change: false,
            };
            let change = Entry {
                pid: 8,
                created: 2,
                change: true,
            };
            let body = serde_json::to_string(&[purge, change]).unwrap();
            assert_eq!(
                body,
                r#"[{"pid":7,"created":1},{"pid":8,"created":2,"change":true}]"#
            );
            let theirs = [
                Earlier { pid: 7, created: 1 },
                Earlier { pid: 8, created: 2 },
            ];
            assert_eq!(serde_json::from_str::<Vec<Earlier>>(&body).unwrap(), theirs);
            assert_eq!(
                parse(Some(&serde_json::to_vec(&theirs[..1]).unwrap())),
                [purge]
            );
        }

        /// #5236 — what a DNS change of the start before left is looked for once it has
        /// ended, and this start's changes wait for that as well. A purge leaves nothing.
        #[test]
        fn a_look_follows_a_change_that_has_ended_and_holds_the_gate() {
            static GATES: [PurgeGate; 2] = [PurgeGate::new(), PurgeGate::new()];
            for (gate, change) in GATES.iter().zip([true, false]) {
                let mut child = sleeper(2);
                let entry = Entry {
                    change,
                    ..entry_of(&child)
                };
                let process = open_running(entry).expect("the live child");
                let (looked_tx, looked) = std::sync::mpsc::channel();
                gate.run_within(Duration::ZERO, move || {
                    see_out(entry, &process, || {
                        let ended = open_running(entry).is_none();
                        std::thread::sleep(Duration::from_millis(500));
                        let _ = looked_tx.send(ended);
                    });
                });
                gate.wait_idle().expect("in flight");
                assert_eq!(looked.try_recv().ok(), change.then_some(true), "{change}");
                let _ = child.wait();
            }
        }

        /// #5236 — a purge is waited for to its end, a DNS change until its program is
        /// 2 min old, whatever a start finds it at and whatever the clock says.
        #[test]
        fn a_change_is_waited_for_until_2_min_after_it_began() {
            const SECOND: u64 = 10_000_000;
            let born = 133_000_000_000_000_000;
            let entry = |change| Entry {
                pid: 7,
                created: born,
                change,
            };
            for (now, left) in [
                (born, 120),
                (born + 30 * SECOND, 90),
                (born + 120 * SECOND, 0),
                (born + 86_400 * SECOND, 0),
                (born - 86_400 * SECOND, 120),
                (0, 120),
                (u64::MAX, 0),
            ] {
                let bound = Some(Duration::from_secs(left));
                assert_eq!(entry(true).bound(now), bound, "{now}");
                assert_eq!(entry(false).bound(now), None, "{now}");
            }

            // And the clock it is held against is the one of a program's birth.
            let mut child = sleeper(5);
            let left = Entry {
                change: true,
                ..entry_of(&child)
            }
            .bound(now())
            .expect("a change has a bound");
            let _ = child.kill();
            let _ = child.wait();
            assert!(
                left > CHANGE_WAIT - Duration::from_secs(20) && left <= CHANGE_WAIT,
                "{left:?}"
            );
        }

        /// #5236 — what a stop's own purge waits for: the DNS changes on the record that
        /// a next start would still wait for as well, and for no longer than that.
        #[test]
        fn a_stops_purge_waits_for_the_changes_alone_and_until_the_youngest_is_2_min_old() {
            const SECOND: u64 = 10_000_000;
            let now = 133_000_000_000_000_000;
            let entry = |pid, age: u64, change| Entry {
                pid,
                created: now - age * SECOND,
                change,
            };
            assert_eq!(wait_script(&[], now), None);
            let none = [entry(7, 5, false), entry(8, 120, true), entry(9, 600, true)];
            assert_eq!(wait_script(&none, now), None, "a purge, and two too old");
            let some = [none[0], entry(10, 100, true), none[1], entry(11, 30, true)];
            let (pids, script) = wait_script(&some, now).expect("two to wait for");
            assert_eq!(pids, [10, 11]);
            assert!(script.contains("-Id 10,11 "), "{script}");
            assert!(script.contains("-Timeout 90 "), "{script}");
        }

        /// #5236 — the script itself, in PowerShell's constrained language: it waits for
        /// the program by its pid and its creation time, and then goes on. No DNS cmdlet
        /// runs here: what follows the wait is a line of the test's.
        #[test]
        fn the_wait_ends_with_the_program_or_at_its_bound_and_not_for_another_of_its_pid() {
            // Whether the program still runs behind the wait, and how long that took.
            let behind = |entry: Entry, now: u64| {
                let (_, wait) = wait_script(&[entry], now).expect("one to wait for");
                let script = format!(
                    "$ExecutionContext.SessionState.LanguageMode = 'ConstrainedLanguage'; \
                     {wait}$ExecutionContext.SessionState.LanguageMode; \
                     @(Get-Process -Id {} -ErrorAction SilentlyContinue | \
                       Where-Object {{ -not $_.HasExited }}).Count",
                    entry.pid
                );
                let from = Instant::now();
                let out = Command::new("powershell")
                    .args(["-NoProfile", "-Command", &script])
                    .output()
                    .expect("powershell runs");
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(err.is_empty(), "{err}");
                let out = String::from_utf8_lossy(&out.stdout);
                let mut lines = out.lines().map(str::trim);
                assert_eq!(lines.next(), Some("ConstrainedLanguage"));
                (lines.next() == Some("1"), from.elapsed())
            };
            let change = |child: &Child| Entry {
                change: true,
                ..entry_of(child)
            };

            let mut child = sleeper(15);
            let entry = change(&child);
            let (runs, _) = behind(entry, entry.created);
            assert!(!runs, "it has ended by then");
            let _ = child.wait();

            let mut child = sleeper(60);
            let entry = change(&child);
            // As one that has a second left of its 2 min.
            let (runs, took) = behind(entry, entry.created + 1_190_000_000);
            assert!(runs && took >= Duration::from_secs(1), "{runs} {took:?}");
            // One created at another time had this pid before.
            let other = Entry {
                created: entry.created - 1,
                ..entry
            };
            let (runs, took) = behind(other, other.created);
            assert!(runs && took < Duration::from_secs(40), "{runs} {took:?}");
            let _ = child.kill();
            let _ = child.wait();
        }

        /// #5236 — a DNS change that never ends holds the next start's changes for its
        /// bound and no longer, and no look follows it.
        #[test]
        fn a_change_that_does_not_end_holds_the_gate_for_its_bound_alone() {
            static GATE: PurgeGate = PurgeGate::new();
            let mut child = sleeper(30);
            let change = Entry {
                change: true,
                ..entry_of(&child)
            };
            let process = open_running(change).expect("the live child");
            // As one that is half a second short of its 2 min.
            let old = Entry {
                created: change.created - 1_195_000_000,
                ..change
            };
            let (looked_tx, looked) = std::sync::mpsc::channel();
            assert!(!GATE.run_within(Duration::ZERO, move || {
                see_out(old, &process, || {
                    let _ = looked_tx.send(());
                });
            }));
            let waited = GATE.wait_idle().expect("in flight");
            assert!(waited < Duration::from_secs(20), "{waited:?}");
            assert!(looked.recv().is_err(), "this start's changes go on now");
            assert!(
                child.try_wait().expect("try_wait").is_none(),
                "it still runs"
            );
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// #3291 — the exit-DNS purges still running on a thread of their own. No DNS
/// change made through [`run_cmd`] begins beside them.
#[cfg(any(target_os = "windows", target_os = "linux"))]
static EXIT_DNS_PURGES: PurgeGate = PurgeGate::new();

/// #3291 — how many purges are in flight, and the condition their ends signal.
/// A purge counts from before its thread starts until it ends, so no DNS change
/// can slip in between.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub(crate) struct PurgeGate {
    in_flight: std::sync::Mutex<u32>,
    ended: tokio::sync::Notify,
    /// #5223 — nobody waits any more: the process ends.
    given_up: std::sync::atomic::AtomicBool,
    /// A test's, for which there is no thread to be had.
    #[cfg(test)]
    no_thread: bool,
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
impl PurgeGate {
    pub(crate) const fn new() -> Self {
        Self {
            in_flight: std::sync::Mutex::new(0),
            ended: tokio::sync::Notify::const_new(),
            given_up: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            no_thread: false,
        }
    }

    #[cfg(all(test, target_os = "windows"))]
    const fn without_threads() -> Self {
        let mut gate = Self::new();
        gate.no_thread = true;
        gate
    }

    /// Run `purge` on a thread of its own and wait for it for up to `wait`.
    /// Returns whether it ended within `wait`. A purge that panics still ends.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn run_within(
        &'static self,
        wait: Duration,
        purge: impl FnOnce() + Send + 'static,
    ) -> bool {
        self.tries_within(wait, |_| purge())
    }

    /// `run_within` for a `purge` that tries again. It is told whether the thread is
    /// its own: with none to be had it runs here, where it has one try.
    pub(crate) fn tries_within(
        &'static self,
        wait: Duration,
        purge: impl FnOnce(bool) + Send + 'static,
    ) -> bool {
        /// Counts the purge out when it ends, however it ends.
        struct Ends(&'static PurgeGate);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.end();
            }
        }

        *self.lock() += 1;
        let purge = Arc::new(std::sync::Mutex::new(Some(purge)));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let theirs = Arc::clone(&purge);
        let work = move || {
            let ends = Ends(self);
            let purge = theirs.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(purge) = purge {
                purge(true);
            }
            drop(ends);
            let _ = done_tx.send(());
        };
        let thread = std::thread::Builder::new().name("exit-dns-purge".into());
        #[cfg(test)]
        let spawned = !self.no_thread && thread.spawn(work).is_ok();
        #[cfg(not(test))]
        let spawned = thread.spawn(work).is_ok();
        if !spawned {
            // No thread to run it on: run it here, unbounded, as before. The
            // purge is load-bearing and the bound is not.
            let _ends = Ends(self);
            let purge = purge.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(purge) = purge {
                purge(false);
            }
            return true;
        }
        !matches!(
            done_rx.recv_timeout(wait),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        )
    }

    /// Wait in this thread until no purge is in flight. How long that took, or `None`
    /// where none was.
    #[cfg(all(test, target_os = "windows"))]
    fn wait_idle(&self) -> Option<Duration> {
        let from = std::time::Instant::now();
        if !self.busy() {
            return None;
        }
        let waits = tokio::runtime::Builder::new_current_thread().build();
        waits.expect("a runtime").block_on(self.idle());
        Some(from.elapsed())
    }

    /// Whether a purge is in flight. Not once the process ends ([`Self::give_up`]):
    /// no DNS change begins then.
    fn busy(&self) -> bool {
        *self.lock() > 0 && !self.given_up.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Ends as soon as this is not [`Self::busy`].
    async fn idle(&self) {
        loop {
            // Listening before the look, so an end between the two is heard.
            let mut ended = std::pin::pin!(self.ended.notified());
            ended.as_mut().enable();
            if !self.busy() {
                return;
            }
            ended.await;
        }
    }

    /// #5223 — the process ends, and the caller lets no change start any more:
    /// one that waits here held the runtime for its whole budget.
    #[cfg(any(target_os = "windows", test))]
    fn give_up(&self) {
        let _in_flight = self.lock();
        self.given_up
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.ended.notify_waiters();
    }

    /// Whether [`Self::give_up`] was called.
    #[cfg(target_os = "windows")]
    fn has_given_up(&self) -> bool {
        self.given_up.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn end(&self) {
        let mut in_flight = self.lock();
        *in_flight = in_flight.saturating_sub(1);
        self.ended.notify_waiters();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, u32> {
        self.in_flight.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// FR-97 P1c — macOS DNS through the SCDynamicStore, the way a VPN client
/// publishes it: a `State:/Network/Service/<ours>/DNS` dictionary that
/// configd merges into the system resolver configuration (`scutil --dns`).
///
/// Every key is added as a TEMPORARY value of one session this process holds
/// for its whole life, so configd removes them when the process ends, however
/// it ends. Measured on a tart Mac before any of this was written: the holder
/// of a key SIGKILLed, the key gone within 1–3 s (two keys in one session,
/// both); a key written without the temporary flag survived its writer. So a
/// crash cannot leave this host's DNS pointed at a resolver that died with it.
///
/// Measured on the same VM, with an unreachable resolver as the oracle:
/// - `SupplementalMatchDomains = [<zone>]` sends exactly that zone's names to
///   its servers (`www.apple.com` failed, `www.google.com` still resolved);
/// - `[""]` sends EVERY name there (it becomes resolver #1), while a more
///   specific zone keeps its own servers;
/// - `SupplementalMatchDomainsNoSearch = 1` keeps the zone out of the search
///   list, as `~zone` does on Linux;
/// - `ServerPort` (#5308, measured on macOS 15, 26 and 27 runners) is one port
///   for all of a key's servers, honoured by `getaddrinfo` in a split zone and
///   in the catch-all, and by each of two keys with a port of its own.
///
/// `ROOMLERD_MACOS_DNS_STEER=0` turns all of it off (`roomler status` then
/// says `DNS NOT steered`, as before).
#[cfg(target_os = "macos")]
mod scdns {
    use std::net::SocketAddrV4;
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;

    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder};

    /// The exit node's catch-all. One per host: one daemon, one exit.
    pub(super) const EXIT_KEY: &str = "State:/Network/Service/roomler-exit-dns/DNS";

    /// MagicDNS for one overlay adapter (`utunN`), so sibling orgs' zones
    /// coexist. Only alphanumerics reach the key.
    pub(super) fn split_key(link: &str) -> String {
        let link: String = link.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        format!("State:/Network/Service/roomler-dns-{link}/DNS")
    }

    pub(super) fn enabled() -> bool {
        crate::env::flag("MACOS_DNS_STEER", true)
    }

    enum Op {
        Set {
            key: String,
            server: SocketAddrV4,
            domains: Vec<String>,
            done: mpsc::Sender<bool>,
        },
        Remove {
            key: String,
            done: mpsc::Sender<bool>,
        },
    }

    /// The one session, owned by a thread for the rest of the process (an
    /// `SCDynamicStore` is not `Send`). `None` when it cannot be opened.
    fn keeper() -> Option<&'static mpsc::Sender<Op>> {
        static KEEPER: OnceLock<Option<mpsc::Sender<Op>>> = OnceLock::new();
        KEEPER
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel::<Op>();
                let (ready, opened) = mpsc::channel::<bool>();
                std::thread::Builder::new()
                    .name("roomler-scdns".into())
                    .spawn(move || {
                        let Some(store) = SCDynamicStoreBuilder::new("roomlerd").build() else {
                            let _ = ready.send(false);
                            return;
                        };
                        let _ = ready.send(true);
                        for op in rx {
                            match op {
                                Op::Set {
                                    key,
                                    server,
                                    domains,
                                    done,
                                } => {
                                    let _ =
                                        done.send(add_temporary(&store, &key, server, &domains));
                                }
                                Op::Remove { key, done } => {
                                    let _ = done.send(store.remove(key.as_str()));
                                }
                            }
                        }
                    })
                    .ok()?;
                opened.recv().ok().filter(|ok| *ok).map(|_| tx)
            })
            .as_ref()
    }

    fn add_temporary(
        store: &SCDynamicStore,
        key: &str,
        server: SocketAddrV4,
        domains: &[String],
    ) -> bool {
        let strings = |v: &[String]| -> CFArray<CFString> {
            CFArray::from_CFTypes(&v.iter().map(|s| CFString::new(s)).collect::<Vec<_>>())
        };
        let mut pairs = vec![
            (
                CFString::new("ServerAddresses").as_CFType(),
                strings(&[server.ip().to_string()]).as_CFType(),
            ),
            (
                CFString::new("SupplementalMatchDomains").as_CFType(),
                strings(domains).as_CFType(),
            ),
            (
                CFString::new("SupplementalMatchDomainsNoSearch").as_CFType(),
                CFNumber::from(1).as_CFType(),
            ),
        ];
        // #5308 — 53 is what a key without a port means.
        if server.port() != super::DNS_PORT {
            pairs.push((
                CFString::new("ServerPort").as_CFType(),
                CFNumber::from(i32::from(server.port())).as_CFType(),
            ));
        }
        let dict: CFDictionary<CFType, CFType> = CFDictionary::from_CFType_pairs(&pairs);
        // An ADD refuses a key that exists, so a re-steer replaces ours.
        store.remove(key);
        let key = CFString::new(key);
        // SAFETY: a live session and two live CF objects; configd copies them.
        unsafe {
            system_configuration_sys::dynamic_store::SCDynamicStoreAddTemporaryValue(
                store.as_concrete_TypeRef(),
                key.as_concrete_TypeRef(),
                dict.as_concrete_TypeRef() as _,
            ) != 0
        }
    }

    /// Publish `key`; `false` when the session is unavailable or configd
    /// refused it (not root, say).
    pub(super) async fn set(key: String, server: SocketAddrV4, domains: Vec<String>) -> bool {
        tokio::task::spawn_blocking(move || {
            let Some(keeper) = keeper() else {
                return false;
            };
            let (done, answer) = mpsc::channel();
            keeper
                .send(Op::Set {
                    key,
                    server,
                    domains,
                    done,
                })
                .is_ok()
                && answer.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    }

    /// Withdraw `key`. Synchronous, for a `Drop`.
    pub(super) fn remove(key: &str) -> bool {
        let Some(keeper) = keeper() else {
            return false;
        };
        let (done, answer) = mpsc::channel();
        keeper
            .send(Op::Remove {
                key: key.to_string(),
                done,
            })
            .is_ok()
            && answer.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    }
}

/// #5315 — which nameserver the resolver forwards to, and never itself.
pub(super) mod upstream;

#[cfg(test)]
mod tests {
    use super::*;

    /// The resolver a steer of these tests names.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    const AT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53);

    /// FR-97 P3h — which hosts' resolvers reach systemd-resolved, from the
    /// files the fleet census read (2026-10-19).
    #[test]
    fn a_resolver_that_never_asks_resolved_is_named() {
        let ubuntu_nss =
            "passwd: files systemd\nhosts:          files mdns4_minimal [NOTFOUND=return] dns\n";
        let fedora_nss = "hosts:      files myhostname resolve [!UNAVAIL=return] dns\n";
        let stub = "# This is /run/systemd/resolve/stub-resolv.conf\nnameserver 127.0.0.53\noptions edns0 trust-ad\nsearch .\n";

        // Ubuntu: nsswitch has no `resolve`, but resolv.conf is resolved's stub.
        assert_eq!(
            resolver_bypass(ubuntu_nss, stub, "/run/systemd/resolve/stub-resolv.conf"),
            None
        );
        // Fedora: nss-resolve asks resolved whatever resolv.conf says.
        assert_eq!(
            resolver_bypass(fedora_nss, "nameserver 192.0.2.1\n", "/etc/resolv.conf"),
            None
        );

        // WSL: its own generated file, the Windows host's DNS proxy.
        let wsl = "# This file was automatically generated by WSL.\nnameserver 10.255.255.254\nsearch lan\n";
        assert_eq!(
            resolver_bypass(ubuntu_nss, wsl, "/mnt/wsl/resolv.conf").as_deref(),
            Some("/mnt/wsl/resolv.conf asks 10.255.255.254, and nsswitch has no `resolve`")
        );
        // resolved's non-stub file lists the upstreams themselves: bypassed too.
        assert!(
            resolver_bypass(
                ubuntu_nss,
                "nameserver 192.0.2.53\n",
                "/run/systemd/resolve/resolv.conf"
            )
            .is_some()
        );
        // The FIRST nameserver is the one glibc asks.
        assert!(
            resolver_bypass(
                ubuntu_nss,
                "nameserver 192.0.2.1\nnameserver 127.0.0.53\n",
                "/etc/resolv.conf"
            )
            .is_some()
        );
        // Comments never count, on either side.
        assert!(
            resolver_bypass(
                "#hosts: files resolve\nhosts: files dns\n",
                "# nameserver 127.0.0.53\nnameserver 192.0.2.1\n",
                "/etc/resolv.conf"
            )
            .is_some()
        );
        assert_eq!(
            resolver_bypass("", "", "/etc/resolv.conf").as_deref(),
            Some("/etc/resolv.conf names no nameserver, and nsswitch has no `resolve`")
        );
    }

    /// Build a minimal A/IN query for `name` (labels, no compression).
    fn query_for(name: &str, qtype: u16) -> Vec<u8> {
        let mut m = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            m.push(label.len() as u8);
            m.extend_from_slice(label.as_bytes());
        }
        m.push(0);
        m.extend_from_slice(&qtype.to_be_bytes());
        m.extend_from_slice(&[0, 1]); // CLASS IN
        m
    }

    #[test]
    fn parses_question_name_and_type() {
        let q = parse_question(&query_for("devbox.myorg.roomler.net", 1)).unwrap();
        assert_eq!(q.qname, "devbox.myorg.roomler.net");
        assert_eq!(q.qtype, 1);
    }

    #[test]
    fn a_answer_is_well_formed() {
        let query = query_for("devbox.myorg.roomler.net", 1);
        let q = parse_question(&query).unwrap();
        let resp = build_a(&query, q.qend, Ipv4Addr::new(100, 64, 0, 7));
        assert_eq!(&resp[0..2], &query[0..2]); // ID echoed
        assert_eq!(resp[2] & 0x80, 0x80); // QR set
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1); // ANCOUNT
        // Last 4 bytes are the A record's IP.
        assert_eq!(&resp[resp.len() - 4..], &[100, 64, 0, 7]);
        // Name pointer to the question.
        assert_eq!(&resp[q.qend..q.qend + 2], &[0xC0, 0x0C]);
    }

    #[tokio::test]
    async fn in_zone_hit_answers_a_and_miss_is_nxdomain() {
        let mut map = HashMap::new();
        map.insert("devbox".to_string(), Ipv4Addr::new(100, 64, 0, 7));
        let cfg = DnsConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            magic_domain: "myorg.roomler.net".into(),
            upstream: "127.0.0.1:0".parse().unwrap(),
            names: Arc::new(RwLock::new(map)),
            answer_aaaa: true,
            hand_over: None,
        };

        let hit = build_response(&query_for("devbox.myorg.roomler.net", 1), &cfg)
            .await
            .unwrap();
        assert_eq!(u16::from_be_bytes([hit[6], hit[7]]), 1); // one answer
        assert_eq!(&hit[hit.len() - 4..], &[100, 64, 0, 7]);

        let miss = build_response(&query_for("ghost.myorg.roomler.net", 1), &cfg)
            .await
            .unwrap();
        assert_eq!(miss[3] & 0x0F, 3); // NXDOMAIN
        assert_eq!(u16::from_be_bytes([miss[6], miss[7]]), 0); // no answers
    }

    #[tokio::test]
    async fn aaaa_answers_derived_v6_and_kill_switch_reverts_to_nodata() {
        let mut map = HashMap::new();
        map.insert("devbox".to_string(), Ipv4Addr::new(100, 64, 0, 7));
        let mut cfg = DnsConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            magic_domain: "myorg.roomler.net".into(),
            upstream: "127.0.0.1:0".parse().unwrap(),
            names: Arc::new(RwLock::new(map)),
            answer_aaaa: true,
            hand_over: None,
        };

        // In-zone AAAA → one answer whose RDATA is the DERIVED overlay v6.
        let hit = build_response(&query_for("devbox.myorg.roomler.net", 28), &cfg)
            .await
            .unwrap();
        assert_eq!(u16::from_be_bytes([hit[6], hit[7]]), 1); // one answer
        let want = derive_overlay_v6(Ipv4Addr::new(100, 64, 0, 7)).octets();
        assert_eq!(&hit[hit.len() - 16..], &want);
        // The answer RR's TYPE field is AAAA (28).
        let rr = hit.len() - 16 - 10; // RDATA(16) + RDLEN(2)+TTL(4)+CLASS(2)+TYPE(2)
        assert_eq!(&hit[rr..rr + 2], &[0, 28]);

        // Bare label AAAA resolves the same way.
        let bare = build_response(&query_for("devbox", 28), &cfg)
            .await
            .unwrap();
        assert_eq!(&bare[bare.len() - 16..], &want);

        // Unknown in-zone name stays NXDOMAIN on AAAA too.
        let miss = build_response(&query_for("ghost.myorg.roomler.net", 28), &cfg)
            .await
            .unwrap();
        assert_eq!(miss[3] & 0x0F, 3);

        // Kill switch: AAAA → NODATA (name exists, zero answers, rcode 0).
        cfg.answer_aaaa = false;
        let off = build_response(&query_for("devbox.myorg.roomler.net", 28), &cfg)
            .await
            .unwrap();
        assert_eq!(off[3] & 0x0F, 0);
        assert_eq!(u16::from_be_bytes([off[6], off[7]]), 0);
        // A records are unaffected by the switch.
        let a = build_response(&query_for("devbox.myorg.roomler.net", 1), &cfg)
            .await
            .unwrap();
        assert_eq!(&a[a.len() - 4..], &[100, 64, 0, 7]);
    }

    #[tokio::test]
    async fn bare_known_label_resolves() {
        let mut map = HashMap::new();
        map.insert("devbox".to_string(), Ipv4Addr::new(100, 64, 0, 9));
        let cfg = DnsConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            magic_domain: "myorg.roomler.net".into(),
            upstream: "127.0.0.1:0".parse().unwrap(),
            names: Arc::new(RwLock::new(map)),
            answer_aaaa: true,
            hand_over: None,
        };
        let resp = build_response(&query_for("devbox", 1), &cfg).await.unwrap();
        assert_eq!(&resp[resp.len() - 4..], &[100, 64, 0, 9]);
    }

    /// #2213 — the field case. Clients ask and close their port before the
    /// answer lands (the Windows DNS client giving up on a slow reply); each
    /// reply draws an ICMP port-unreachable, which Windows reports on the NEXT
    /// receive as `WSAECONNRESET` (10054). The resolver must still answer the
    /// client after them. Linux never reports that on an unconnected socket,
    /// so this passes there either way; Windows is where it discriminates.
    #[tokio::test]
    async fn replies_to_closed_ports_do_not_kill_the_resolver() {
        let port = {
            let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            probe.local_addr().unwrap().port()
        };
        let cfg = DnsConfig {
            bind: format!("127.0.0.1:{port}").parse().unwrap(),
            magic_domain: "myorg.roomler.net".into(),
            upstream: "127.0.0.1:0".parse().unwrap(),
            names: Arc::new(RwLock::new(HashMap::new())),
            answer_aaaa: true,
            hand_over: None,
        };
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let resolver = tokio::spawn(run(cfg, tx));
        rx.changed().await.unwrap();
        assert!(*rx.borrow_and_update(), "the resolver should bind");

        let server: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let probe = query_for(&format!("{PROBE_LABEL}.myorg.roomler.net"), 1);
        for _ in 0..3 {
            // Blocking socket, no await between send and close: on this
            // current-thread runtime the resolver cannot answer before the
            // port is gone.
            let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            gone.send_to(&probe, server).unwrap();
            drop(gone);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&probe, server).await.unwrap();
        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .expect("the resolver must still answer after replies to closed ports")
            .unwrap();
        assert!(n > 0);
        resolver.abort();
    }

    /// FR-72 — the resolver OWNS its port for as long as its task lives, and
    /// gives it back the moment the task is aborted.
    ///
    /// The runtime is scoped to one WS session and used to spawn this task
    /// without keeping the handle, so a reconnect's resolver lost the bind to
    /// its own dead predecessor and MagicDNS stayed off until the process
    /// restarted. Field-measured on a corp laptop as two starts 14 s apart:
    /// `resolver up` then `bind failed; resolver off … AddressAlreadyInUse`.
    /// It reads exactly like a third-party `:53` squatter and is not one.
    ///
    /// ⚠️ The second bind MUST fail while the first task lives — otherwise this
    /// test would pass on the broken code too, proving only that binding works.
    /// That assertion is the negative control and is the point of the test.
    #[tokio::test]
    async fn an_aborted_resolver_releases_its_port_for_the_next_one() {
        // A port nothing else holds: bind ephemeral, note it, drop it.
        let port = {
            let probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            probe.local_addr().unwrap().port()
        };
        let cfg = |p: u16| DnsConfig {
            bind: format!("127.0.0.1:{p}").parse().unwrap(),
            magic_domain: "myorg.roomler.net".into(),
            upstream: "127.0.0.1:0".parse().unwrap(),
            names: Arc::new(RwLock::new(HashMap::new())),
            answer_aaaa: true,
            hand_over: None,
        };

        // The first value the resolver publishes about itself.
        async fn first_report(rx: &mut tokio::sync::watch::Receiver<bool>) -> bool {
            rx.changed().await.expect("resolver dropped its reporter");
            *rx.borrow_and_update()
        }

        let (tx1, mut rx1) = tokio::sync::watch::channel(false);
        let first = tokio::spawn(run(cfg(port), tx1));
        assert!(
            first_report(&mut rx1).await,
            "the first resolver should bind"
        );

        // Negative control: while it lives, nobody else gets the port.
        let (tx2, mut rx2) = tokio::sync::watch::channel(false);
        let loser = tokio::spawn(run(cfg(port), tx2));
        assert!(
            !first_report(&mut rx2).await,
            "a second resolver must NOT be able to bind while the first holds the \
             port — if this passes, the test cannot detect the leak it exists for"
        );

        // The fix: the runtime aborts the task on teardown, and the port frees.
        first.abort();
        let _ = first.await;

        // FR-72 P2 — the loser is still RETRYING, so it becomes the owner on its
        // own. This is the whole point: before it, a resolver that lost the port
        // once stayed off for the daemon's lifetime even after the holder left,
        // and MagicDNS sat dead for hours with the port free the entire time.
        let recovered = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if *rx2.borrow_and_update() {
                    return true;
                }
                if rx2.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            recovered,
            "a resolver that lost the bind must retry and take the port once it \
             frees — otherwise one momentary conflict is permanent"
        );
        loser.abort();
    }

    /// #5308 — the resolver is on port 53 unless its device hands that port
    /// over, and then macOS is told another. Port 53 is not handed over where
    /// the organisation's own nameserver is this Mac: that one answers there,
    /// and what we forward to it would come back to us.
    #[test]
    fn the_resolver_leaves_port_53_only_to_a_device_that_hands_it_over() {
        let own = Ipv4Addr::new(100, 65, 0, 5);
        let at = |port| SocketAddrV4::new(own, port);
        let away: SocketAddr = "192.0.2.53:53".parse().unwrap();

        let (bind, hand_over) = resolver_at(own, away, None);
        assert_eq!(bind, at(53));
        assert!(hand_over.is_none());

        let utun = DnsHandOver::new(own);
        for (upstream, port_53) in [
            (away, true),
            (SocketAddr::from((own, 5353)), true),
            (SocketAddr::from((own, 53)), false),
        ] {
            let (bind, hand_over) = resolver_at(own, upstream, Some(utun.clone()));
            assert_eq!(bind, at(953), "upstream {upstream}");
            assert_eq!(
                hand_over.map(|h| h.port_53),
                Some(port_53),
                "upstream {upstream}"
            );
        }
    }

    /// Two ports of loopback that were free a moment ago.
    #[cfg(unix)]
    async fn two_free_ports() -> (u16, u16) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        (
            a.local_addr().unwrap().port(),
            b.local_addr().unwrap().port(),
        )
    }

    /// A Mac's resolver on two ports of loopback, as [`run`] starts it, and
    /// what it says of itself.
    #[cfg(unix)]
    fn beside_macos(
        (system, handed): (u16, u16),
        hand_over: HandOver,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let system = SocketAddr::from((Ipv4Addr::LOCALHOST, system));
        let peer = Ipv4Addr::new(100, 65, 0, 9);
        let cfg = DnsConfig {
            bind: system,
            magic_domain: "zone.test".into(),
            upstream: "127.0.0.1:9".parse().unwrap(),
            names: Arc::new(RwLock::new(HashMap::from([("peer".to_string(), peer)]))),
            answer_aaaa: true,
            hand_over: Some(hand_over.clone()),
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        let bind = move || std::future::ready(BesideMacos::bind(system, handed, &hand_over));
        (
            tokio::spawn(run_with(cfg, tx, bind, serve_beside_macos)),
            rx,
        )
    }

    /// Whether the resolver on this port of loopback answers for the peer.
    #[cfg(unix)]
    async fn answers_on(port: u16) -> bool {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.send_to(&query_for("peer.zone.test", 1), (Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut buf = [0u8; 512];
        match tokio::time::timeout(Duration::from_secs(2), c.recv(&mut buf)).await {
            Ok(Ok(n)) => buf[..n].ends_with(&[100, 65, 0, 9]),
            _ => false,
        }
    }

    /// Waits until the resolver says `up` of itself.
    #[cfg(unix)]
    async fn says(rx: &mut tokio::sync::watch::Receiver<bool>, up: bool) -> bool {
        let said = rx.wait_for(|b| *b == up);
        tokio::time::timeout(Duration::from_secs(15), said)
            .await
            .is_ok_and(|r| r.is_ok())
    }

    /// #5308 — both sockets of a Mac's resolver answer, and port 53 is handed
    /// over exactly as long as they are there: not before, and not after the
    /// runtime has ended the task. Where port 53 is another server's, there is
    /// one socket, and the second port stays free.
    #[cfg(unix)]
    #[tokio::test]
    async fn port_53_is_handed_over_as_long_as_both_sockets_answer() {
        let (system, handed) = two_free_ports().await;
        let utun = DnsHandOver::new(Ipv4Addr::LOCALHOST);
        assert_eq!(utun.hands_53_and_is_up(), (false, false));
        let hand_over = HandOver {
            utun: utun.clone(),
            port_53: true,
        };
        let (task, mut rx) = beside_macos((system, handed), hand_over);
        assert!(says(&mut rx, true).await, "it binds");
        assert_eq!(utun.hands_53_and_is_up(), (true, true));
        assert!(answers_on(system).await, "where macOS asks");
        assert!(answers_on(handed).await, "where the utun hands port 53");
        task.abort();
        let _ = task.await;
        assert_eq!(utun.hands_53_and_is_up(), (false, false), "ended");

        let hand_over = HandOver {
            utun: utun.clone(),
            port_53: false,
        };
        let (task, mut rx) = beside_macos((system, handed), hand_over);
        assert!(says(&mut rx, true).await, "it binds again");
        assert_eq!(utun.hands_53_and_is_up(), (false, true));
        assert!(answers_on(system).await);
        UdpSocket::bind((Ipv4Addr::LOCALHOST, handed))
            .await
            .expect("the second port is nobody's");
        task.abort();
    }

    /// #5308 — with its second port taken the resolver is not there at all: it
    /// says so, so nothing steers the OS at it and `/etc/resolv.conf` never
    /// names a port 53 nobody answers. It keeps neither socket, tries again,
    /// and is there once the port is free.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resolver_without_its_second_socket_is_not_up_and_tries_again() {
        let (system, handed) = two_free_ports().await;
        let holder = UdpSocket::bind((Ipv4Addr::LOCALHOST, handed))
            .await
            .unwrap();
        let utun = DnsHandOver::new(Ipv4Addr::LOCALHOST);
        let hand_over = HandOver {
            utun: utun.clone(),
            port_53: true,
        };
        let (task, mut rx) = beside_macos((system, handed), hand_over);
        rx.changed().await.unwrap();
        assert!(!*rx.borrow_and_update(), "one socket of two is not up");
        assert_eq!(utun.hands_53_and_is_up(), (false, false));
        UdpSocket::bind((Ipv4Addr::LOCALHOST, system))
            .await
            .expect("and it does not keep the first");
        drop(holder);
        assert!(says(&mut rx, true).await, "the port is free again");
        assert_eq!(utun.hands_53_and_is_up(), (true, true));
        assert!(answers_on(handed).await);
        task.abort();
    }

    /// #3291 — a purge past its bound: the start goes on, the purge still runs
    /// to its end, and a DNS change made meanwhile is not started, and says so at
    /// once. The end of the purge says when it can be.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[tokio::test]
    async fn a_purge_past_its_bound_still_ends_and_no_dns_change_begins_beside_it() {
        static GATE: PurgeGate = PurgeGate::new();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let ended_in_time = GATE.run_within(Duration::from_millis(50), move || {
            held.recv().unwrap();
        });
        assert!(!ended_in_time, "past its bound, the caller goes on");

        let (runs, asked) = crate::start::stand_ins::each_runs();
        let at = AT;
        let changes = async {
            let zone = async { configure_os(at, "a.invalid", None).await.err() };
            let zone = tokio::time::timeout(Duration::from_secs(5), zone);
            assert_eq!(zone.await, Ok(Some(Step::NotStarted)), "still to be made");
            assert_eq!(
                steer_default_dns(at, None, &Arc::default()).await,
                Step::NotStarted
            );
            assert_eq!(unsteer_default_dns().await, Step::NotStarted);
            assert!(changes_wait() && asked.lock().unwrap().is_empty());

            let go_on = tokio::time::timeout(Duration::from_millis(200), changes_go_on());
            assert!(go_on.await.is_err(), "the purge still runs");
            let go_on = tokio::time::timeout(Duration::from_secs(5), changes_go_on());
            let (go_on, ()) = tokio::join!(go_on, async { release.send(()).unwrap() });
            assert!(go_on.is_ok(), "its end is heard");
            assert!(!changes_wait());
            assert_eq!(
                steer_default_dns(at, None, &Arc::default()).await,
                Step::Done
            );
        };
        let changes = crate::start::STAND_IN.scope(runs, changes);
        PURGES.scope(&GATE, changes).await;
    }

    /// A zone's steer beside a purge of the start: nothing is asked for and it reads as
    /// put off, and it is made as soon as the purge has ended, with no wait of its own.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[tokio::test]
    async fn a_zones_steer_is_put_off_beside_a_purge_and_then_made() {
        static GATE: PurgeGate = PurgeGate::new();
        let (release, held) = std::sync::mpsc::channel::<()>();
        GATE.run_within(Duration::ZERO, move || {
            let _ = held.recv();
        });
        let (runs, asked) = crate::start::stand_ins::each_runs();
        let steer = async {
            let mut zone = ZoneSteer::default();
            assert!(!zone.make(AT, "a.invalid", None).await);
            assert!(zone.is_put_off() && !zone.active());
            assert!(!zone.is_due(), "not beside the purge");
            assert!(asked.lock().unwrap().is_empty(), "{asked:?}");
            release.send(()).unwrap();
            let go_on = tokio::time::timeout(Duration::from_secs(5), changes_go_on());
            assert!(go_on.await.is_ok());
            assert!(zone.is_due(), "at once");
            assert!(zone.make(AT, "a.invalid", None).await);
            assert!(zone.active() && !zone.is_put_off() && !zone.is_due());
            assert_eq!(asked.lock().unwrap().len(), 2, "{asked:?}");
        };
        let steer = crate::start::STAND_IN.scope(runs, steer);
        PURGES.scope(&GATE, steer).await;
    }

    /// In use, the zone's program is asked for again, and the status says so. Not
    /// there, the steer reads as the failure it is, and is tried again all the same.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_zones_steer_that_cannot_start_reads_as_failed() {
        use crate::start::stand_ins::{each_runs, none_is_there, none_starts};
        static GATE: PurgeGate = PurgeGate::new();
        let mut zone = ZoneSteer::default();
        for (stand_in, made, put_off) in [
            (none_starts().0, false, true),
            (none_is_there().0, false, false),
            (none_starts().0, false, true),
            (each_runs().0, true, false),
        ] {
            let make = zone.make(AT, "a.invalid", None);
            let make = PURGES.scope(&GATE, crate::start::STAND_IN.scope(stand_in, make));
            assert_eq!(make.await, made);
            assert_eq!((zone.is_put_off(), zone.active()), (put_off, made));
            assert!(!zone.is_due(), "not at once");
        }
        let (runs, _) = each_runs();
        crate::start::STAND_IN.sync_scope(runs, || PURGES.sync_scope(&GATE, || drop(zone)));
    }

    /// A change whose program was not started has not happened: a zone's setup gives
    /// no guard, and none of its later programs is asked for.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_dns_change_whose_program_did_not_start_is_still_to_be_made() {
        use crate::start::stand_ins::{none_is_there, none_starts};
        static GATE: PurgeGate = PurgeGate::new();
        let at = AT;
        // In use, it is waited for. Not there, it reads as the failure it is.
        for ((none, asked), want) in [
            (none_starts(), Step::NotStarted),
            (none_is_there(), Step::CannotStart),
        ] {
            let changes = async {
                assert_eq!(configure_os(at, "a.invalid", None).await.err(), Some(want));
                assert_eq!(steer_default_dns(at, None, &Arc::default()).await, want);
                assert_eq!(unsteer_default_dns().await, want);
            };
            let changes = crate::start::STAND_IN.scope(none, changes);
            PURGES.scope(&GATE, changes).await;
            assert_eq!(asked.lock().unwrap().len(), 3, "{asked:?}");
        }
    }

    /// A zone's rule that its guard could not take out is taken out by a thread, which
    /// counts as a purge in flight until its program has run. An error that passes does
    /// not end it, and three of them in a row do.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_zones_rule_that_stays_is_taken_out_later() {
        use crate::start::stand_ins::{
            each_runs, fails_with, held_for, none_is_there, none_starts,
        };
        use crate::start::{STAND_IN, WAITS};
        static GATE: PurgeGate = PurgeGate::new();
        let each = Duration::from_millis(1);
        let ends = |stand_in| {
            let guard = DnsOsGuard {
                magic_domain: "a.invalid".into(),
                link: String::new(),
                active: true,
                bypassed: None,
            };
            let end = || PURGES.sync_scope(&GATE, || drop(guard));
            WAITS.sync_scope(each, || STAND_IN.sync_scope(stand_in, end));
        };
        let idle = || tokio::time::timeout(Duration::from_secs(20), GATE.idle());
        // The first is the guard's own.
        for ((stand_in, asked), asks) in [
            (each_runs(), 1),
            (held_for(4), 5),
            (fails_with(&[true, false, false]), 4),
            (fails_with(&[true, false, false, true, false, false]), 7),
            (none_is_there(), 4),
        ] {
            ends(stand_in);
            assert!(idle().await.is_ok(), "{asks}");
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), asks, "{asked:?}");
            assert!(asked.iter().all(|a| a.contains(".a.invalid")), "{asked:?}");
        }
        ends(none_starts().0);
        assert!(GATE.busy(), "in use for good: still to be taken out");
        GATE.give_up();
    }

    /// With no thread to be had, what tries again has one try in its caller, which goes
    /// on: a rule that outlives its runtime, and the purge of a start.
    #[cfg(target_os = "windows")]
    #[test]
    fn with_no_thread_to_be_had_there_is_one_try() {
        use crate::start::stand_ins::held_for;
        use crate::start::{STAND_IN, WAITS};
        static GATE: PurgeGate = PurgeGate::without_threads();
        let (held, asked) = held_for(5);
        WAITS.sync_scope(Duration::from_millis(1), || {
            STAND_IN.sync_scope(held, || PURGES.sync_scope(&GATE, unsteer_later));
        });
        assert_eq!(asked.lock().unwrap().len(), 1, "{asked:?}");
        assert!(!GATE.busy());

        let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let theirs = runs.clone();
        let ended = GATE.tries_within(Duration::ZERO, move |own_thread| {
            let run = || match theirs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0..5 => Err(roomler_no_wait::Held.into()),
                _ => Ok(()),
            };
            tries_of_a_purge(own_thread, run, || false);
        });
        assert!(ended && !GATE.busy());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// What a DNS change of the start before may have left goes as at the first look: on
    /// a thread of its own the purge is run until it has its program, or the process
    /// ends, and without one it has one try. Where nothing is left none runs.
    #[cfg(target_os = "windows")]
    #[test]
    fn what_a_change_left_is_purged_as_at_the_first_look() {
        use ours::Left;
        let runs = |left: Left, own_thread: bool, held: u32, ends_after: u32| {
            let runs = std::cell::Cell::new(0);
            let run = || {
                runs.set(runs.get() + 1);
                match runs.get() <= held {
                    true => Err(roomler_no_wait::Held.into()),
                    false => Ok(()),
                }
            };
            purge_what_is_left(own_thread, || left, run, || runs.get() >= ends_after);
            runs.get()
        };
        let unsure = || Left::Unsure("the store does not open".into());
        assert_eq!(runs(Left::Nothing, true, 0, u32::MAX), 0);
        for left in [Left::Zones, Left::CatchAll, unsure()] {
            let said = format!("{left:?}");
            assert_eq!(runs(left.clone(), true, 0, u32::MAX), 1, "{said}: free");
            assert_eq!(runs(left.clone(), true, 4, u32::MAX), 5, "{said}: in use");
            assert_eq!(runs(left.clone(), true, 4, 3), 3, "{said}: the end");
            assert_eq!(runs(left, false, 4, u32::MAX), 1, "{said}: no thread");
        }
    }

    /// #3291 — a purge that ends within its bound is waited for, as before the
    /// bound, and leaves nothing for a DNS change to wait on.
    #[test]
    fn a_purge_within_its_bound_is_waited_for() {
        static GATE: PurgeGate = PurgeGate::new();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let purge_ran = Arc::clone(&ran);
        assert!(GATE.run_within(Duration::from_secs(10), move || {
            purge_ran.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!GATE.busy());
    }

    /// #5223 — a stop while a DNS change waits for a slow purge: nobody waits for it
    /// any longer. The purge goes on.
    #[tokio::test]
    async fn a_stop_holds_no_dns_change_behind_a_slow_purge() {
        static GATE: PurgeGate = PurgeGate::new();
        let (release, held) = std::sync::mpsc::channel::<()>();
        assert!(!GATE.run_within(Duration::ZERO, move || {
            let _ = held.recv();
        }));
        let waits = tokio::time::timeout(Duration::from_millis(300), GATE.idle());
        assert!(waits.await.is_err(), "the control: it waits for the purge");
        let waits = tokio::time::timeout(Duration::from_secs(10), GATE.idle());
        let (went_on, ()) = tokio::join!(waits, async { GATE.give_up() });
        assert!(went_on.is_ok() && !GATE.busy());
        assert_eq!(*GATE.lock(), 1, "the purge still runs");
        release.send(()).unwrap();
    }

    /// #3291 — a purge that panics still counts out, so no DNS change waits on
    /// it forever.
    #[test]
    fn a_purge_that_panics_holds_no_dns_change() {
        static GATE: PurgeGate = PurgeGate::new();
        assert!(GATE.run_within(Duration::from_secs(10), || { panic!("the purge failed") }));
        assert!(!GATE.busy());
    }
}

/// FR-97 P1c — on a real Mac, as root: CI's `macos_kernel_tests` step runs
/// these under `sudo` with `ROOMLER_TUN_KERNEL_TEST=1`.
#[cfg(all(test, target_os = "macos"))]
pub(super) mod macos_kernel_tests {
    use super::scdns;
    use std::io::Write as _;

    pub(in crate::overlay) fn scutil_dns() -> String {
        let out = std::process::Command::new("scutil")
            .arg("--dns")
            .output()
            .expect("scutil --dns");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `nameserver[0]` of resolver #1 in the main (unscoped) configuration.
    fn first_resolver(dns: &str) -> Option<String> {
        dns.lines()
            .skip_while(|l| !l.starts_with("resolver #1"))
            .find(|l| l.trim_start().starts_with("nameserver[0]"))
            .and_then(|l| l.split(':').nth(1))
            .map(|s| s.trim().to_string())
    }

    /// The first name server of the resolver that serves `zone`, and the port
    /// `scutil` prints for it, if it prints one.
    pub(in crate::overlay) fn resolver_of(dns: &str, zone: &str) -> Option<(String, Option<u16>)> {
        let value = |l: &str| l.split(':').nth(1).map(|v| v.trim().to_string());
        let block = dns.split("\nresolver #").find(|b| {
            b.lines()
                .any(|l| l.trim_start().starts_with("domain") && l.contains(zone))
        })?;
        let line = |name: &str| {
            block
                .lines()
                .find(|l| l.trim_start().starts_with(name))
                .and_then(value)
        };
        Some((
            line("nameserver[0]")?,
            line("port").and_then(|p| p.parse().ok()),
        ))
    }

    /// configd applies a change within a few seconds (1–4 s measured).
    async fn within_10s(pred: impl Fn(&str) -> bool) -> bool {
        for _ in 0..100 {
            if pred(&scutil_dns()) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    fn kernel_test() -> bool {
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!("skipping: set ROOMLER_TUN_KERNEL_TEST=1 (needs root)");
            return false;
        }
        true
    }

    /// A split zone and the catch-all reach the system resolver
    /// configuration, the zone stays out of the search list, and each comes
    /// out again when it is withdrawn.
    #[tokio::test]
    async fn the_split_zone_and_the_catch_all_reach_the_resolver_configuration() {
        if !kernel_test() {
            return;
        }
        let zone = "roomler-p1c-ci.example";
        let key = scdns::split_key("utun-ci");
        assert!(
            scdns::set(
                key.clone(),
                "192.0.2.53:953".parse().unwrap(),
                vec![zone.into()]
            )
            .await,
            "configd refused the zone"
        );
        assert!(
            within_10s(|d| resolver_of(d, zone) == Some(("192.0.2.53".into(), Some(953)))).await,
            "the zone never reached the resolver configuration with its port:\n{}",
            scutil_dns()
        );
        // #5308 — and a key on port 53 names none, as before.
        assert!(
            scdns::set(
                key.clone(),
                "192.0.2.53:53".parse().unwrap(),
                vec![zone.into()]
            )
            .await,
            "configd refused the zone"
        );
        assert!(
            within_10s(|d| resolver_of(d, zone) == Some(("192.0.2.53".into(), None))).await,
            "a key on port 53 names a port:\n{}",
            scutil_dns()
        );
        assert!(
            !scutil_dns()
                .lines()
                .any(|l| l.contains("search domain") && l.contains(zone)),
            "NoSearch ignored: the zone is in the search list"
        );
        assert!(scdns::remove(&key));
        assert!(
            within_10s(|d| !d.contains(zone)).await,
            "the zone stayed after it was withdrawn:\n{}",
            scutil_dns()
        );

        assert!(
            scdns::set(
                scdns::EXIT_KEY.into(),
                "192.0.2.54:53".parse().unwrap(),
                vec![String::new()]
            )
            .await,
            "configd refused the catch-all"
        );
        assert!(
            within_10s(|d| first_resolver(d).as_deref() == Some("192.0.2.54")).await,
            "the catch-all is not resolver #1:\n{}",
            scutil_dns()
        );
        assert!(scdns::remove(scdns::EXIT_KEY));
        assert!(
            within_10s(|d| first_resolver(d).as_deref() != Some("192.0.2.54")).await,
            "the catch-all stayed after it was withdrawn"
        );
    }

    /// The property P1c stands on: configd drops a TEMPORARY key when the
    /// process holding its session dies by SIGKILL. `scutil` plays the
    /// daemon (`add … temporary`), so this guards macOS itself — the day it
    /// stops holding, a crashed daemon would leave the host's DNS on a dead
    /// resolver, and this is where that should show first.
    #[tokio::test]
    async fn a_killed_holder_takes_its_temporary_keys_with_it() {
        if !kernel_test() {
            return;
        }
        let zone = "roomler-p1c-kill.example";
        let mut holder = std::process::Command::new("scutil")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("scutil");
        {
            let stdin = holder.stdin.as_mut().expect("stdin");
            write!(
                stdin,
                "d.init\nd.add ServerAddresses * 192.0.2.55\n\
                 d.add SupplementalMatchDomains * {zone}\n\
                 add State:/Network/Service/roomler-p1c-kill/DNS temporary\n"
            )
            .expect("write");
            stdin.flush().expect("flush");
        }
        assert!(
            within_10s(|d| d.contains(zone)).await,
            "the holder's key never appeared:\n{}",
            scutil_dns()
        );
        holder.kill().expect("SIGKILL");
        let _ = holder.wait();
        assert!(
            within_10s(|d| !d.contains(zone)).await,
            "a SIGKILLed session's TEMPORARY key survived:\n{}",
            scutil_dns()
        );
    }
}
