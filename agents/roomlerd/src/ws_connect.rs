// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2187 — the control WS and DERP dial through `tunnel_core::ctl_dns`.
//!
//! `connect_async(url)` resolves the URL's host on every attempt through the OS
//! resolver, and with an exit's DNS steer in force that means through the exit.
//! An exit whose DNS stops answering while its carrier stays up is never torn
//! down, so a control WS that dropped could not reconnect at all: every attempt
//! waited out the resolver and failed, and the device stayed offline for as long
//! as the exit's DNS did.
//!
//! [`connect`] dials the remembered address instead and hands the URL itself to
//! the handshake, so TLS still verifies the server's NAME (SNI and certificate)
//! and the `Host` header is unchanged. Only where the address comes from moves.
//!
//! #5385 — a name that nothing is remembered for is dialled as `connect_async`
//! dials it, in its order and with no limit on one address. Only its lookup is
//! `ctl_dns`'s: on a thread that no stop waits for, and remembered. No dial here
//! reads a proxy setting, and none ever did.
//!
//! FR-171 — and at a start, where the lookup takes longer than
//! [`LAST_ADDRESS_AFTER`], the control connection dials the address the server
//! answered at before ([`crate::last_address`]) beside it ([`dial_control`]).
//!
//! #3656 — and [`dial`] is how the daemon's long-lived credentials travel: the
//! agent JWT on `/ws` and the control plane's `/derp`, and a regional relay's
//! admission ticket. Each rides `Authorization: Bearer`, and the URL names the
//! endpoint, the role and the tenant only, because a request line is what
//! access logs and inspecting proxies record. A server or relay older than the
//! header gets one redial in the query form, and that endpoint keeps the query
//! form for [`upgrade_auth::QUERY_FORM_FOR`]; a verdict on the credential
//! itself never sends it into a URL.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use roomler_ai_remote_control::upgrade_auth::{self, Carrier};
use tokio::net::TcpStream;
use tokio::time::error::Elapsed;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri, header};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config, connect_async,
};
use tracing::{debug, info};

use crate::last_address::LastAddresses;

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// One address's TCP connect; the caller's own timeout bounds the whole dial.
const PER_ADDR_CONNECT: Duration = Duration::from_secs(10);

/// FR-171 — how long a start's lookup of its server's name has before the address the
/// server answered at before is dialled beside it. A lookup whose question is lost once
/// is still in time: Windows and macOS ask again after 1 s.
pub(crate) const LAST_ADDRESS_AFTER: Duration = Duration::from_secs(2);

/// FR-28 — the flat redials one outage may spend on one socket before the ladder
/// takes over. This spends 15 to 30 s of waiting, and the slowest of the 14 rolls
/// read had a median socket back at 26 s. A 502 that outlasts them is not a roll.
const FLAT_REDIALS_PER_OUTAGE: u32 = 30;

/// FR-28 — the wait before one flat redial, drawn per dial. At most 1 s, so a
/// socket is back within a second of its pod listening; drawn, because a roll
/// ends a whole fleet's sockets in the same millisecond.
pub(crate) const FLAT_REDIAL_WAIT_MS: std::ops::RangeInclusive<u64> = 500..=1000;

/// FR-28 — redial at a flat pace while the front load balancer answers 502.
///
/// The front pins a tenant to one pod with no failover (`max_fails=0`,
/// `proxy_next_upstream off`), so through a roll it answers 502 until the
/// replacement listens, and a socket on the ladder then waits out whichever step
/// comes next: the medians of 14 rolls sat on 7.5, 15 and 26 s.
///
/// ⚠️ #2221's rule binds: a server that accepts and drops must climb, or a fleet
/// reconnects to it every second. So only a 502 at the upgrade is flat, and an
/// accepted socket that does not last refills nothing: [`Self::connection_ended`]
/// keeps #2221's bar.
///
/// ⚠️ A 502 can also come from a corporate proxy, for hours. The allowance is what
/// bounds that: one outage costs one socket at most [`FLAT_REDIALS_PER_OUTAGE`]
/// extra dials, and then the ordinary ladder runs from the step it had reached.
///
/// A flat redial never moves the ladder, in either direction. [`Self::off`] spends
/// nothing and always answers `None`, so a loop that holds it runs exactly as it
/// did before this existed.
#[derive(Clone, Debug)]
pub struct FlatRedial {
    allowance: u32,
    left: u32,
    proven_after: Duration,
}

impl FlatRedial {
    /// The ladder, untouched: the default, and every regional relay.
    pub fn off() -> Self {
        Self::with_limits(0, crate::signaling::LADDER_PROVEN_AFTER)
    }

    pub fn on() -> Self {
        Self::with_limits(
            FLAT_REDIALS_PER_OUTAGE,
            crate::signaling::LADDER_PROVEN_AFTER,
        )
    }

    /// The switch: `ws_flat_redial` in the config, or `ROOMLERD_WS_FLAT_REDIAL`,
    /// read as every opt-in gate is: `1`, `true`, `yes` or `on`, and anything
    /// else, a typo included, leaves the ladder.
    pub fn from_config() -> Self {
        if tunnel_core::env::flag("WS_FLAT_REDIAL", false) {
            Self::on()
        } else {
            Self::off()
        }
    }

    /// A test's own allowance and bar, since the real bar is 30 s of waiting.
    #[doc(hidden)]
    pub fn with_limits(allowance: u32, proven_after: Duration) -> Self {
        Self {
            allowance,
            left: allowance,
            proven_after,
        }
    }

    /// The wait in place of the ladder's after a failed dial, spending one redial.
    /// `None` means the ladder decides: not a 502, or nothing left to spend.
    pub fn step(&mut self, lb_502: bool) -> Option<Duration> {
        if !lb_502 || self.left == 0 {
            return None;
        }
        self.left -= 1;
        Some(Duration::from_millis(rand::random_range(
            FLAT_REDIAL_WAIT_MS,
        )))
    }

    /// Flat redials this outage has left, for the log line.
    pub fn left(&self) -> u32 {
        self.left
    }

    /// An accepted connection ended after `lasted`. Only one past #2221's bar
    /// earns the next outage its redials back.
    pub fn connection_ended(&mut self, lasted: Duration) {
        if lasted >= self.proven_after {
            self.restart();
        }
    }

    /// The network moved, so the outage this allowance belonged to is over.
    pub fn restart(&mut self) {
        self.left = self.allowance;
    }
}

/// FR-28 — the answer [`FlatRedial`] is about: the load balancer has no process
/// behind this tenant's pin. Our own routes never answer 502 on these upgrades.
pub fn is_lb_502(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Http(resp) if resp.status().as_u16() == 502)
}

/// #3656 — the long-lived credential one dial presents, and the name the query
/// form gives it. `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    value: String,
    query_name: &'static str,
}

impl Credential {
    /// The agent JWT, on `/ws` and the control plane's `/derp`: `token=` in
    /// the query form.
    pub fn token(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            query_name: "token",
        }
    }

    /// A regional relay's admission ticket: `ticket=` in the query form.
    pub fn ticket(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            query_name: "ticket",
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credential({}=<redacted>)", self.query_name)
    }
}

/// #3656 — one native dial: a URL that names the endpoint, the role and the
/// tenant, and the credential that goes with it, which the URL never holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dial {
    pub url: String,
    pub credential: Credential,
}

/// #3656 — the upgrade request for `dial` with its credential in `carrier`:
/// an `Authorization: Bearer` header whose value is marked sensitive, or the
/// query form a server or relay older than the header reads. Never both.
pub fn request(dial: &Dial, carrier: Carrier) -> Result<Request, tungstenite::Error> {
    let Credential { value, query_name } = &dial.credential;
    match carrier {
        Carrier::Header => {
            let mut request = dial.url.as_str().into_client_request()?;
            let mut bearer = HeaderValue::from_str(&format!("Bearer {value}"))?;
            bearer.set_sensitive(true);
            request.headers_mut().insert(header::AUTHORIZATION, bearer);
            Ok(request)
        }
        Carrier::Query => {
            let sep = if dial.url.contains('?') { '&' } else { '?' };
            let value = crate::signaling::urlencode(value);
            format!("{}{sep}{query_name}={value}", dial.url).into_client_request()
        }
    }
}

/// #3656 — dial with the credential in a header, each attempt bounded by
/// `per_dial`, and hand back the last answer.
///
/// A header-only dial refused with no verdict on the credential (the bare 401
/// or 400 of a server or relay older than the header, or our own challenge
/// that saw no credential because something on the way dropped the header)
/// gets ONE redial in the query form. If that one upgrades, the endpoint is
/// noted and its dials take the query form for [`upgrade_auth::QUERY_FORM_FOR`].
/// A refusal that names an error is final: dialling again would only put a
/// refused credential into a URL to hear the same answer.
pub async fn dial(
    dial: &Dial,
    per_dial: Duration,
) -> Result<Result<(Ws, Response), tungstenite::Error>, Elapsed> {
    dial_control(dial, per_dial, &LastAddresses::default()).await
}

/// [`dial`] for the control connection, which can go by the address that `last` has
/// kept for its server, while nothing has answered for the server's name yet.
pub(crate) async fn dial_control(
    dial: &Dial,
    per_dial: Duration,
    last: &LastAddresses,
) -> Result<Result<(Ws, Response), tungstenite::Error>, Elapsed> {
    let notes = upgrade_auth::query_form_notes();
    let endpoint = upgrade_auth::endpoint_of(&dial.url);
    let first = notes.carrier_for(endpoint);
    let answer = dial_with(dial, first, per_dial, last).await;
    if first == Carrier::Query || !asks_for_query_form(&answer) {
        return answer;
    }
    debug!(
        %endpoint,
        "upgrade refused with no verdict on the credential (a server or relay older than \
         the header, or a header dropped on the way); dialling once more with it in the query"
    );
    let again = dial_with(dial, Carrier::Query, per_dial, last).await;
    if matches!(again, Ok(Ok(_))) {
        notes.note_query_form(endpoint);
        info!(
            %endpoint,
            "this endpoint took the credential only in the query: its dials carry it there \
             for the next 6 h (#3656)"
        );
    }
    again
}

/// FR-22 P5a — one dial, with the credential where this endpoint's dials
/// carry it now, and nothing after it: no redial in the query form and no
/// note. For a dial nothing depends on (a hand-over probe): a header dropped
/// on the way is then a refusal for its record, and only a dial the daemon
/// needs ever moves a credential into a URL.
pub async fn dial_as_noted(
    dial: &Dial,
    per_dial: Duration,
) -> Result<Result<(Ws, Response), tungstenite::Error>, Elapsed> {
    let endpoint = upgrade_auth::endpoint_of(&dial.url);
    let carrier = upgrade_auth::query_form_notes().carrier_for(endpoint);
    dial_with(dial, carrier, per_dial, &LastAddresses::default()).await
}

async fn dial_with(
    dial: &Dial,
    carrier: Carrier,
    per_dial: Duration,
    last: &LastAddresses,
) -> Result<Result<(Ws, Response), tungstenite::Error>, Elapsed> {
    let request = match request(dial, carrier) {
        Ok(request) => request,
        Err(e) => return Ok(Err(e)),
    };
    let front = front_of(request.uri());
    let done = tokio::time::timeout(per_dial, connect_or_last(request, last)).await;
    // Ended by its limit: as after a dial that failed, the next one gets a fresh look.
    if let (Err(_), Some(front)) = (&done, front) {
        tunnel_core::ctl_dns::distrust(&front);
    }
    done
}

/// Whether a dial's answer is a refusal [`upgrade_auth::asks_for_query_form`]
/// reads as a request for the query form.
fn asks_for_query_form(
    answer: &Result<Result<(Ws, Response), tungstenite::Error>, Elapsed>,
) -> bool {
    let Ok(Err(tungstenite::Error::Http(refused))) = answer else {
        return false;
    };
    let challenges = refused.headers().get_all(header::WWW_AUTHENTICATE);
    upgrade_auth::asks_for_query_form(
        refused.status().as_u16(),
        challenges.iter().filter_map(|v| v.to_str().ok()),
    )
}

/// FR-171 — a connection by its server's name, and past [`LAST_ADDRESS_AFTER`] one at
/// the address that `last` has kept for it, beside the lookup. What stands first is the
/// connection.
async fn connect_by_name_or_last(
    request: Request,
    last: &LastAddresses,
) -> Result<(Ws, Response), tungstenite::Error> {
    let Some(server) = proven_by_name(request.uri()) else {
        return connect_by_address(request).await;
    };
    // On the heap: held by value, the two take more of the stack than a debug build's
    // worker thread has, under the loop's own future.
    let by_last = Box::pin(connect_by_last(request.clone(), &server, last));
    let by_name = Box::pin(connect_by_address(request));
    first_to_stand(by_name, || tunnel_core::ctl_dns::knows(&server), by_last).await
}

/// `by_name`, and once [`LAST_ADDRESS_AFTER`] has passed with the name not `known`,
/// `by_last` beside it. The first that stands wins.
///
/// Only an open connection counts for `by_last`: what a machine at the old address
/// answers is not the server's word. And as soon as the name is known, `by_name` ends
/// this as it ends a dial without `by_last`.
async fn first_to_stand<T, E>(
    by_name: impl Future<Output = Result<T, E>>,
    known: impl Fn() -> bool,
    by_last: impl Future<Output = Option<T>>,
) -> Result<T, E> {
    let mut by_name = std::pin::pin!(by_name);
    if known() {
        return by_name.await;
    }
    if let Ok(done) = tokio::time::timeout(LAST_ADDRESS_AFTER, &mut by_name).await {
        return done;
    }
    if known() {
        return by_name.await;
    }
    let mut by_last = std::pin::pin!(by_last);
    tokio::select! {
        done = &mut by_name => match done {
            Err(e) if !known() => by_last.await.ok_or(e),
            done => done,
        },
        stood = &mut by_last => match stood {
            Some(stood) => Ok(stood),
            None => by_name.await,
        },
    }
}

/// Dials what `last` has kept for `server`, one address after the other and each one once,
/// while its name is not known. The connection that stands says where the server is to
/// everybody who asks for the name ([`tunnel_core::ctl_dns::reached`]).
async fn connect_by_last(
    request: Request,
    server: &str,
    last: &LastAddresses,
) -> Option<(Ws, Response)> {
    for (address, ago) in last.of(server) {
        if tunnel_core::ctl_dns::knows(server) {
            break;
        }
        info!(
            %server,
            %address,
            reached_hours_ago = ago.as_secs() / 3600,
            "the server's name has not been answered for yet; dialling the address it \
             was reached at before"
        );
        // As with an address from a lookup: the dial's own limit is for what comes after
        // the TCP connection, a server that is slow for once.
        let stood = match first_to_connect(&[address], Some(PER_ADDR_CONNECT)).await {
            Ok(stream) => client_async_tls_with_config(request.clone(), stream, None, None).await,
            Err(e) => Err(tungstenite::Error::Io(e)),
        };
        match stood {
            Ok(stood) => {
                tunnel_core::ctl_dns::reached(server, address);
                info!(%server, %address, "connected at the address of before");
                return Some(stood);
            }
            Err(e) => info!(%server, %address, %e, "no connection at the address of before"),
        }
    }
    None
}

/// `connect_async`, with the host's address from `ctl_dns`. An address literal
/// takes `connect_async`'s own path unchanged.
async fn connect_by_address(request: Request) -> Result<(Ws, Response), tungstenite::Error> {
    let Some((host, port)) = host_port(request.uri()) else {
        return connect_async(request).await;
    };
    if host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
        return connect_async(request).await;
    }
    let hostport = tunnel_core::ctl_dns::hostport(&host, port);
    let remembered = tunnel_core::ctl_dns::resolve_to_dial(&hostport).await;
    let (addrs, per_addr) = if remembered.is_empty() {
        let asked = tunnel_core::ctl_dns::ask_to_dial(&hostport).await;
        (asked.map_err(tungstenite::Error::Io)?, None)
    } else {
        (remembered, Some(PER_ADDR_CONNECT))
    };
    let done = match first_to_connect(&addrs, per_addr).await {
        Ok(stream) => client_async_tls_with_config(request, stream, None, None).await,
        Err(e) => Err(tungstenite::Error::Io(e)),
    };
    // An HTTP answer (a 401, say) proves the address. With anything else, every
    // address failed or the server may have moved: the next attempt gets a fresh look.
    if let Err(e) = &done
        && !matches!(e, tungstenite::Error::Http(_))
    {
        tunnel_core::ctl_dns::distrust(&hostport);
    }
    done
}

/// The first of `addrs`, in their order, that takes a connection, each within
/// `per_addr`. Or the last one's error.
async fn first_to_connect(
    addrs: &[SocketAddr],
    per_addr: Option<Duration>,
) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::other("no address to dial");
    for addr in addrs {
        let connect = TcpStream::connect(addr);
        let done = match per_addr {
            Some(limit) => tokio::time::timeout(limit, connect).await,
            None => Ok(connect.await),
        };
        last = match done {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => e,
            Err(_) => std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("connect to {addr} timed out"),
            ),
        };
    }
    Err(last)
}

/// The one way every WebSocket of this daemon dials.
///
/// FR-22 P6 — an upgrade it completes, on any of its paths (the remembered
/// address, an address literal, or a name nothing knows), tells the loops that
/// listen on its server's `host:port` that the path there works
/// ([`upgrades_to`]). Only an opened socket counts: a refusal, an I/O failure
/// and a timeout tell nobody.
pub async fn connect(request: Request) -> Result<(Ws, Response), tungstenite::Error> {
    connect_or_last(request, &LastAddresses::default()).await
}

/// [`connect`], with what `last` has kept for the server ([`dial_control`]).
async fn connect_or_last(
    request: Request,
    last: &LastAddresses,
) -> Result<(Ws, Response), tungstenite::Error> {
    let front = front_of(request.uri());
    let done = connect_by_name_or_last(request, last).await;
    if let (Ok(_), Some(front)) = (&done, &front) {
        upgraded(front);
    }
    done
}

/// Host and port of a `ws(s)://` URL, the scheme's default port when it has none.
fn host_port(uri: &Uri) -> Option<(String, u16)> {
    let host = uri.host()?.to_string();
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss") | Some("https") => 443,
        _ => 80,
    });
    Some((host, port))
}

/// FR-171 — the `host:port` of a server that proves its name: reached over TLS, and
/// named by a name. Only such a server's address is kept, and dialled without a lookup.
/// Without TLS anybody at that address would be taken for the server, and be told the
/// device's credential.
fn proven_by_name(uri: &Uri) -> Option<String> {
    if !matches!(uri.scheme_str(), Some("wss" | "https")) {
        return None;
    }
    let (host, port) = host_port(uri)?;
    let literal = host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok();
    (!literal).then(|| tunnel_core::ctl_dns::hostport(&host, port))
}

/// FR-171 — keeps the address that the control connection `ws` to `url` stands on, for
/// the next start, and has it count as in use meanwhile ([`stands`]).
pub(crate) fn keep_address(
    last: &LastAddresses,
    url: &str,
    ws: &Ws,
) -> Option<tunnel_core::ctl_dns::StandsOn> {
    let server = url.parse::<Uri>().ok().and_then(|uri| proven_by_name(&uri));
    if let (Some(server), Some(address)) = (server, tcp_peer(ws)) {
        last.reached(&server, address);
    }
    stands(ws)
}

/// FR-22 P6 — the switch for the control loops' path wake: `ws_path_wake` in
/// the config, or `ROOMLERD_WS_PATH_WAKE`, read as every default-on gate is:
/// only `0`, `false`, `no` or `off` turns it off. Read once per loop, where
/// its context is built.
pub fn path_wake_from_config() -> bool {
    tunnel_core::env::flag("WS_PATH_WAKE", true)
}

/// FR-22 P6 — one counter per server, keyed `host:port` as `ctl_dns` keys the
/// host's addresses, so the control socket's `/ws` and the relay's `/derp`
/// share one. A counter exists once a loop listens ([`upgrades_to`]), and it
/// lives as long as the process: there is one per server a loop dials.
type UpgradeCounters =
    std::sync::Mutex<std::collections::HashMap<String, tokio::sync::watch::Sender<u64>>>;

fn upgrade_counters() -> &'static UpgradeCounters {
    static COUNTERS: std::sync::OnceLock<UpgradeCounters> = std::sync::OnceLock::new();
    COUNTERS.get_or_init(Default::default)
}

/// The `host:port` a URL's server is counted under.
fn front_of(uri: &Uri) -> Option<String> {
    host_port(uri).map(|(host, port)| tunnel_core::ctl_dns::hostport(&host, port))
}

/// [`front_of`] for `url`: what `ctl_dns` has the server's addresses under.
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
pub(crate) fn front_of_url(url: &str) -> Option<String> {
    front_of(&url.parse::<Uri>().ok()?)
}

/// FR-22 P6 — a loop's ear for the upgrades this process completes to `url`'s
/// host and port, whatever their path. `changed` answers at the next one; one
/// before this call is seen already. `None` for a URL with no host.
pub fn upgrades_to(url: &str) -> Option<tokio::sync::watch::Receiver<u64>> {
    let front = front_of(&url.parse::<Uri>().ok()?)?;
    let mut counters = upgrade_counters().lock().unwrap_or_else(|e| e.into_inner());
    let counter = counters
        .entry(front)
        .or_insert_with(|| tokio::sync::watch::channel(0).0);
    Some(counter.subscribe())
}

/// One upgrade to `front` completed: every loop that listens hears it.
fn upgraded(front: &str) {
    let counters = upgrade_counters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(counter) = counters.get(front) {
        counter.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// FR-156 P2b1b — the address a connected socket reached: its TCP peer, read
/// off the stream itself, so the same on each of [`connect`]'s paths (the
/// remembered address, an address literal, a name nothing knows). `None` when
/// the OS no longer knows it (the connection has already ended).
pub fn tcp_peer(ws: &Ws) -> Option<std::net::SocketAddr> {
    ws.get_ref().get_ref().peer_addr().ok()
}

/// FR-171 — the address that `ws` stands on is in use for as long as what this returns
/// lives, so an exit's default route goes on leaving it out. For a connection that stays:
/// the control connection and `/derp`. A dial needs none, for an address is left out for
/// a while after its last use.
pub(crate) fn stands(ws: &Ws) -> Option<tunnel_core::ctl_dns::StandsOn> {
    tcp_peer(ws).map(|address| tunnel_core::ctl_dns::stands_on(address.ip()))
}

/// FR-156 P2b1b — a control socket to `url` is connected: netstate keeps the
/// address it reached under its server's `host:port`, as P6 counts its
/// upgrades, and looks up the route toward it at each sample
/// (`netstate::note_control_peer`). The server and the address, or `None` for
/// a URL with no host or a socket whose peer is unknown. A build with no
/// overlay has no netstate, and the address goes nowhere.
pub(crate) fn note_control_peer(url: &str, ws: &Ws) -> Option<(String, std::net::SocketAddr)> {
    let server = front_of(&url.parse::<Uri>().ok()?)?;
    let peer = tcp_peer(ws)?;
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    tunnel_core::overlay::netstate::note_control_peer(&server, peer);
    Some((server, peer))
}

/// #3656 — a loopback front for the dial tests. It records what each upgrade
/// presented and answers it as the test says, so one test can stand in for a
/// server or relay older than the header, a newer one, or one in between.
#[cfg(test)]
pub(crate) mod test_front {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http;

    /// What one dial presented.
    #[derive(Clone, Debug)]
    pub(crate) struct Seen {
        /// The request target, path and query.
        pub(crate) uri: String,
        /// The `Authorization` header, if any.
        pub(crate) authorization: Option<String>,
    }

    /// How the front answers one dial.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Verdict {
        Accept,
        /// This status, with this `WWW-Authenticate` if any.
        Refuse(u16, Option<&'static str>),
    }

    pub(crate) type Log = Arc<Mutex<Vec<Seen>>>;

    /// Serve on loopback for the rest of the test: `ws://127.0.0.1:<port>`,
    /// and the log of what each dial presented, in order.
    pub(crate) async fn start(
        decide: impl Fn(&Seen) -> Verdict + Send + Sync + 'static,
    ) -> (String, Log) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}", listener.local_addr().unwrap());
        let log: Log = Arc::default();
        let decide = Arc::new(decide);
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (seen, decide) = (seen.clone(), decide.clone());
                tokio::spawn(async move {
                    // tungstenite's handshake `Callback` fixes the closure's error type.
                    #[allow(clippy::result_large_err)]
                    let answer = |req: &Request,
                                  resp: Response|
                     -> Result<Response, ErrorResponse> {
                        let this = Seen {
                            uri: req.uri().to_string(),
                            authorization: req
                                .headers()
                                .get(http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        };
                        let verdict = decide(&this);
                        seen.lock().unwrap().push(this);
                        match verdict {
                            Verdict::Accept => Ok(resp),
                            Verdict::Refuse(status, challenge) => {
                                let mut refused = ErrorResponse::new(None);
                                *refused.status_mut() = http::StatusCode::from_u16(status).unwrap();
                                if let Some(c) = challenge {
                                    refused.headers_mut().insert(
                                        http::header::WWW_AUTHENTICATE,
                                        http::HeaderValue::from_static(c),
                                    );
                                }
                                Err(refused)
                            }
                        }
                    };
                    if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, answer).await {
                        while let Some(Ok(_)) = ws.next().await {}
                    }
                });
            }
        });
        (base, log)
    }

    /// Every dial the front has seen so far.
    pub(crate) fn seen(log: &Log) -> Vec<Seen> {
        log.lock().unwrap().clone()
    }

    /// The dials the front has seen, once it has seen at least `n`.
    pub(crate) async fn until_seen(log: &Log, n: usize) -> Vec<Seen> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let now = seen(log);
                if now.len() >= n {
                    return now;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the front saw {:?}, wanted {n} dial(s)", seen(log)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// FR-28 — only a 502 spends a redial, and the wait stays inside the bound
    /// that puts a socket back within a second of its pod listening.
    #[test]
    fn a_502_gets_a_wait_of_at_most_a_second_and_nothing_else_does() {
        let mut flat = FlatRedial::on();
        for _ in 0..FLAT_REDIALS_PER_OUTAGE {
            assert_eq!(flat.step(false), None);
            let wait = flat.step(true).expect("the allowance is not spent");
            assert!(
                wait >= Duration::from_millis(500) && wait <= Duration::from_secs(1),
                "{wait:?}"
            );
        }
    }

    /// FR-28 — the allowance is the bound on a 502 that never ends.
    #[test]
    fn the_allowance_runs_out_and_then_the_ladder_decides() {
        let mut flat = FlatRedial::with_limits(2, Duration::from_secs(30));
        assert!(flat.step(true).is_some());
        assert_eq!(flat.left(), 1);
        assert!(flat.step(true).is_some());
        assert_eq!(flat.left(), 0);
        assert_eq!(flat.step(true), None);
        assert_eq!(flat.left(), 0, "nothing below zero");
    }

    /// FR-28 and #2221 — a connection refills the allowance only past the bar:
    /// a server that accepts and drops at once must never earn more flat redials.
    #[test]
    fn only_a_connection_that_lived_refills_the_allowance() {
        let bar = Duration::from_secs(30);
        let mut flat = FlatRedial::with_limits(1, bar);
        assert!(flat.step(true).is_some());
        flat.connection_ended(bar - Duration::from_millis(1));
        assert_eq!(flat.step(true), None, "under the bar refills nothing");
        flat.connection_ended(bar);
        assert!(flat.step(true).is_some(), "at the bar it does");
    }

    /// FR-28 — off is off whatever happens to it: this is what makes a default
    /// build run the ladder it always ran.
    #[test]
    fn off_never_answers_a_502_however_it_is_restarted() {
        let mut flat = FlatRedial::off();
        assert_eq!(flat.step(true), None);
        flat.restart();
        flat.connection_ended(Duration::from_secs(3600));
        assert_eq!(flat.step(true), None);
    }

    /// FR-171 — how a dial went whose name's side ends as `by_name` says and whose
    /// other side ends as `by_last` says, each after its seconds (`None`: never). The
    /// name is known from the second `known` on. Its end, after how long, and whether
    /// the address of before was dialled at all.
    async fn stands(
        by_name: Option<(u64, Result<&'static str, &'static str>)>,
        known: Option<u64>,
        by_last: Option<(u64, Option<&'static str>)>,
    ) -> (Result<&'static str, &'static str>, u64, bool) {
        async fn after<T>(end: Option<(u64, T)>) -> T {
            match end {
                Some((seconds, end)) => {
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    end
                }
                None => std::future::pending().await,
            }
        }
        let began = tokio::time::Instant::now();
        let since = || began.elapsed().as_secs();
        let dialled = std::cell::Cell::new(false);
        let done = first_to_stand(
            after(by_name),
            || known.is_some_and(|at| since() >= at),
            async {
                dialled.set(true);
                after(by_last).await
            },
        )
        .await;
        (done, since(), dialled.get())
    }

    /// FR-171 — a computer whose lookups answer never dials the address of before,
    /// however long its server then takes.
    #[tokio::test(start_paused = true)]
    async fn a_lookup_in_time_leaves_the_address_of_before_alone() {
        let last = Some((0, Some("last")));
        let quick = Some((0, Ok("name")));
        assert_eq!(stands(quick, Some(0), last).await, (Ok("name"), 0, false));
        // The lookup answers after 1 s, and the server after 8 s.
        let slow = Some((8, Ok("name")));
        assert_eq!(stands(slow, Some(1), last).await, (Ok("name"), 8, false));
        assert_eq!(stands(slow, Some(0), last).await, (Ok("name"), 8, false));
        // One that says at once that there is no such name has answered too.
        let none = Some((1, Err("no such name")));
        let (done, after, dialled) = stands(none, None, last).await;
        assert_eq!((done, after, dialled), (Err("no such name"), 1, false));
    }

    /// FR-171 — past [`LAST_ADDRESS_AFTER`] the address of before is dialled beside the
    /// lookup, and what stands first is the connection.
    #[tokio::test(start_paused = true)]
    async fn past_that_what_stands_first_wins() {
        let bound = LAST_ADDRESS_AFTER.as_secs();
        let last = Some((1, Some("last")));
        assert_eq!(
            stands(None, None, last).await,
            (Ok("last"), bound + 1, true)
        );
        // The lookup answers meanwhile: whichever is first.
        let name = Some((bound + 3, Ok("name")));
        let known = Some(bound + 2);
        assert_eq!(
            stands(name, known, last).await,
            (Ok("last"), bound + 1, true)
        );
        for hangs in [None, Some((9, Some("last"))), Some((0, None))] {
            let went = stands(name, known, hangs).await;
            assert_eq!(went, (Ok("name"), bound + 3, true));
        }
    }

    /// FR-171 — a server that has moved costs what it cost: once the name is known, its
    /// dial ends the matter, well or not. A lookup that fails leaves the address of
    /// before its time.
    #[tokio::test(start_paused = true)]
    async fn the_known_name_ends_the_dial_and_a_failed_lookup_does_not() {
        let bound = LAST_ADDRESS_AFTER.as_secs();
        let refused = Some((bound + 2, Err("refused")));
        let last = Some((5, Some("last")));
        assert_eq!(
            stands(refused, Some(bound + 1), last).await,
            (Err("refused"), bound + 2, true)
        );
        assert_eq!(
            stands(refused, None, last).await,
            (Ok("last"), bound + 5, true)
        );
        let dead = Some((5, None));
        assert_eq!(
            stands(refused, None, dead).await,
            (Err("refused"), bound + 5, true)
        );
    }

    /// FR-171 — only a server that proves its name is dialled at an address of before.
    #[test]
    fn only_a_server_with_tls_and_a_name_is_proven_by_name() {
        let of = |url: &str| proven_by_name(&url.parse().unwrap());
        let is = |server: &str| Some(server.to_string());
        assert_eq!(of("wss://server.example/ws"), is("server.example:443"));
        assert_eq!(
            of("wss://server.example:8443/ws"),
            is("server.example:8443")
        );
        assert_eq!(of("ws://server.example/ws"), None);
        assert_eq!(of("ws://server.example:443/ws"), None);
        assert_eq!(of("wss://192.0.2.1/ws"), None);
        assert_eq!(of("wss://[2001:db8::1]:8443/ws"), None);
    }

    /// FR-171 — nothing is kept of a connection without TLS.
    #[tokio::test]
    async fn a_connection_without_tls_is_not_kept() {
        let (base, _log) = test_front::start(|_| test_front::Verdict::Accept).await;
        let port = base.rsplit_once(':').unwrap().1;
        let (ws, _) = connect_async(format!("{base}/ws")).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let last = LastAddresses::beside(&dir.path().join("config.toml"));
        let server = format!("server.t171plain.invalid:{port}");
        keep_address(&last, &format!("ws://{server}/ws"), &ws);
        assert!(last.of(&server).is_empty());
        // The same connection, had it been one by TLS.
        keep_address(&last, &format!("wss://{server}/ws"), &ws);
        assert_eq!(last.of(&server).first().map(|(at, _)| *at), tcp_peer(&ws));
    }

    fn http_answer(status: u16) -> tungstenite::Error {
        tungstenite::Error::Http(Box::new(
            tungstenite::http::Response::builder()
                .status(status)
                .body(None)
                .unwrap(),
        ))
    }

    /// FR-28 — only the load balancer's own answer. `/derp` answers 401 for any
    /// lookup error, a Mongo blip is a 500, and an unmounted module is a 503.
    #[test]
    fn only_a_502_reads_as_the_load_balancer_having_no_pod() {
        assert!(is_lb_502(&http_answer(502)));
        for other in [200, 401, 403, 404, 429, 500, 503, 504] {
            assert!(!is_lb_502(&http_answer(other)), "{other}");
        }
        assert!(!is_lb_502(&tungstenite::Error::ConnectionClosed));
    }

    #[test]
    fn host_port_reads_the_url() {
        let of = |url: &str| host_port(&url.parse().unwrap());
        assert_eq!(
            of("wss://roomler.ai/ws?role=agent&tid=y"),
            Some(("roomler.ai".into(), 443))
        );
        assert_eq!(
            of("ws://relay.example:8080/derp"),
            Some(("relay.example".into(), 8080))
        );
        assert_eq!(of("/ws?role=agent"), None, "no host");
    }

    /// #2187 — the field case in one process: a name the resolver can never
    /// answer (`.invalid`, RFC 2606), remembered from before. The dial goes to
    /// the remembered address and the handshake still carries the NAME, which
    /// the server sees in its `Host` header.
    #[tokio::test]
    // tungstenite's handshake `Callback` fixes the closure's error type.
    #[allow(clippy::result_large_err)]
    async fn a_remembered_name_connects_when_the_resolver_cannot_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let host_seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = std::sync::Arc::clone(&host_seen);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let cb = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                if let Some(h) = req.headers().get("host") {
                    *seen.lock().unwrap() = h.to_str().unwrap_or("").to_string();
                }
                Ok(resp)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(stream, cb)
                .await
                .unwrap();
            ws.send(Message::Text("hello".into())).await.unwrap();
        });

        let hostport = format!("ctl-dns-2187.invalid:{}", local.port());
        tunnel_core::ctl_dns::remember(&hostport, &[local]);
        let url = format!("ws://{hostport}/ws");
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            connect(url.into_client_request().unwrap()),
        )
        .await
        .expect("must not wait on the resolver")
        .expect("connects to the remembered address");
        let first = ws.next().await.unwrap().unwrap();
        assert_eq!(first, Message::Text("hello".into()));
        assert_eq!(*host_seen.lock().unwrap(), hostport, "Host keeps the name");
    }

    /// #3656 — the request each carrier makes: the header form holds the
    /// credential in a sensitive header and the URL unchanged, the query form
    /// in the URL alone, encoded as released clients encode it.
    #[test]
    fn each_carrier_puts_the_credential_in_one_place_only() {
        let control = Dial {
            url: "wss://roomler.ai/ws?role=agent&tid=t1".into(),
            credential: Credential::token("a.b/c+d="),
        };
        let header_form = request(&control, Carrier::Header).unwrap();
        assert_eq!(
            header_form.uri().to_string(),
            "wss://roomler.ai/ws?role=agent&tid=t1"
        );
        let bearer = header_form.headers().get(header::AUTHORIZATION).unwrap();
        assert_eq!(bearer, "Bearer a.b/c+d=");
        assert!(bearer.is_sensitive());
        assert!(
            !format!("{header_form:?}").contains("a.b/c"),
            "{header_form:?}"
        );

        let query_form = request(&control, Carrier::Query).unwrap();
        assert_eq!(
            query_form.uri().to_string(),
            "wss://roomler.ai/ws?role=agent&tid=t1&token=a.b%2Fc%2Bd%3D"
        );
        assert!(query_form.headers().get(header::AUTHORIZATION).is_none());

        let regional = Dial {
            url: "wss://relay.example/derp".into(),
            credential: Credential::ticket("the-ticket"),
        };
        assert_eq!(
            request(&regional, Carrier::Query)
                .unwrap()
                .uri()
                .to_string(),
            "wss://relay.example/derp?ticket=the-ticket"
        );
        assert!(!format!("{control:?}{regional:?}").contains("a.b/c"));
        assert!(!format!("{regional:?}").contains("the-ticket"));
    }

    /// Long enough for a loopback upgrade on a loaded CI runner.
    const PER_DIAL: Duration = Duration::from_secs(20);

    fn control_dial(base: &str) -> Dial {
        Dial {
            url: format!("{base}/ws?role=agent&tid=t1"),
            credential: Credential::token("tok/en"),
        }
    }

    /// The status a refused dial ended on.
    fn refused_with(answer: Result<Result<(Ws, Response), tungstenite::Error>, Elapsed>) -> u16 {
        match answer {
            Ok(Err(tungstenite::Error::Http(refused))) => refused.status().as_u16(),
            Ok(Err(e)) => panic!("refused some other way: {e}"),
            Ok(Ok(_)) => panic!("upgraded"),
            Err(_) => panic!("timed out"),
        }
    }

    /// #3656 — a server older than the header answers a bare 401, and one
    /// behind a middlebox that dropped the header answers our own challenge
    /// with no error. Either gets ONE redial in the query form, with no header,
    /// and the endpoint's next dial goes straight to the query form.
    #[tokio::test]
    async fn a_refusal_with_no_verdict_gets_one_query_redial_that_is_remembered() {
        use test_front::Verdict;
        for challenge in [None, Some(upgrade_auth::CHALLENGE)] {
            // One front each: the note is process-wide, keyed by endpoint.
            let (base, log) = test_front::start(move |seen| {
                if seen.uri.contains("token=") {
                    Verdict::Accept
                } else {
                    Verdict::Refuse(401, challenge)
                }
            })
            .await;
            let control = control_dial(&base);
            dial(&control, PER_DIAL)
                .await
                .unwrap()
                .expect("the query form upgrades");
            let seen = test_front::seen(&log);
            assert_eq!(seen.len(), 2, "{challenge:?}: {seen:?}");
            assert_eq!(seen[0].authorization.as_deref(), Some("Bearer tok/en"));
            assert_eq!(seen[0].uri, "/ws?role=agent&tid=t1");
            assert_eq!(seen[1].authorization, None, "never both: {seen:?}");
            assert_eq!(seen[1].uri, "/ws?role=agent&tid=t1&token=tok%2Fen");

            dial(&control, PER_DIAL)
                .await
                .unwrap()
                .expect("the noted endpoint upgrades");
            let seen = test_front::seen(&log);
            assert_eq!(seen.len(), 3, "one dial, in the query form: {seen:?}");
            assert_eq!(seen[2].authorization, None);
            assert!(seen[2].uri.ends_with("&token=tok%2Fen"), "{seen:?}");
        }
    }

    /// #3656 — a relay older than the header answers a bare 400, and the
    /// redial names the ticket as a released daemon does.
    #[tokio::test]
    async fn a_relay_older_than_the_header_gets_its_ticket_in_the_query() {
        use test_front::Verdict;
        let (base, log) = test_front::start(|seen| {
            if seen.uri.contains("ticket=") {
                Verdict::Accept
            } else {
                Verdict::Refuse(400, None)
            }
        })
        .await;
        let regional = Dial {
            url: format!("{base}/derp?tid=t1"),
            credential: Credential::ticket("the-ticket"),
        };
        dial(&regional, PER_DIAL)
            .await
            .unwrap()
            .expect("the query form upgrades");
        let seen = test_front::seen(&log);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer the-ticket"));
        assert_eq!(seen[0].uri, "/derp?tid=t1");
        assert_eq!(seen[1].authorization, None);
        assert_eq!(seen[1].uri, "/derp?tid=t1&ticket=the-ticket");
    }

    /// #3656 — a verdict on the credential is final: one dial, and the
    /// credential never reaches a URL. Nor does any answer that is not about
    /// the credential start a redial.
    #[tokio::test]
    async fn a_verdict_or_another_answer_is_final() {
        use test_front::Verdict;
        for (status, challenge) in [
            (401, Some(upgrade_auth::CHALLENGE_REFUSED)),
            (400, Some(upgrade_auth::CHALLENGE_BAD_REQUEST)),
            (403, None),
            (500, None),
            (502, None),
            (503, None),
        ] {
            let (base, log) = test_front::start(move |_| Verdict::Refuse(status, challenge)).await;
            let control = control_dial(&base);
            assert_eq!(refused_with(dial(&control, PER_DIAL).await), status);
            let seen = test_front::seen(&log);
            assert_eq!(seen.len(), 1, "{status}: {seen:?}");
            assert_eq!(seen[0].uri, "/ws?role=agent&tid=t1");
            assert_eq!(seen[0].authorization.as_deref(), Some("Bearer tok/en"));
            assert_eq!(
                upgrade_auth::query_form_notes().carrier_for(&format!("{base}/ws")),
                Carrier::Header
            );
        }
    }

    /// FR-22 P5a — a dial nothing depends on carries the credential where
    /// this endpoint's dials carry it now, and nowhere else. On a path that
    /// drops the header it is refused once: no redial in the query form and
    /// no note. After the daemon's own dial has noted the endpoint, it takes
    /// the query form as every dial of that endpoint does.
    #[tokio::test]
    async fn a_dial_as_noted_redials_nothing_and_notes_nothing() {
        use test_front::Verdict;
        let (base, log) = test_front::start(|seen| {
            if seen.uri.contains("token=") {
                Verdict::Accept
            } else {
                Verdict::Refuse(401, None)
            }
        })
        .await;
        let control = control_dial(&base);
        assert_eq!(refused_with(dial_as_noted(&control, PER_DIAL).await), 401);
        let seen = test_front::seen(&log);
        assert_eq!(seen.len(), 1, "one dial, and no redial: {seen:?}");
        assert_eq!(seen[0].uri, "/ws?role=agent&tid=t1");
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer tok/en"));
        assert_eq!(
            upgrade_auth::query_form_notes().carrier_for(&format!("{base}/ws")),
            Carrier::Header,
            "and nothing noted"
        );

        // The daemon's own dial needs the query form here, and notes it.
        dial(&control, PER_DIAL)
            .await
            .unwrap()
            .expect("the query form upgrades");
        dial_as_noted(&control, PER_DIAL)
            .await
            .unwrap()
            .expect("as noted, in the query form");
        let seen = test_front::seen(&log);
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert_eq!(seen[3].authorization, None);
        assert!(seen[3].uri.ends_with("&token=tok%2Fen"), "{seen:?}");
    }

    /// #3656 — a redial refused too notes nothing, and its answer is the one
    /// the dial hands back: a credential that the old server refuses keeps
    /// being offered in the header first.
    #[tokio::test]
    async fn a_redial_refused_too_is_not_remembered() {
        use test_front::Verdict;
        let (base, log) = test_front::start(|_| Verdict::Refuse(401, None)).await;
        let control = control_dial(&base);
        assert_eq!(refused_with(dial(&control, PER_DIAL).await), 401);
        assert_eq!(refused_with(dial(&control, PER_DIAL).await), 401);
        let seen = test_front::seen(&log);
        let carried: Vec<bool> = seen.iter().map(|s| s.authorization.is_some()).collect();
        assert_eq!(carried, [true, false, true, false], "{seen:?}");
    }

    /// FR-22 P6 — an upgrade tells the loops of its server whatever its path:
    /// the relay's `/derp` wakes the ear on `/ws` of the same host and port,
    /// and not one on another port. A name served from the address cache
    /// tells its loops as an address literal does.
    #[tokio::test]
    async fn an_upgrade_tells_the_loops_of_its_host_and_port() {
        use test_front::Verdict;
        let (base, _log) = test_front::start(|_| Verdict::Accept).await;
        let (elsewhere, _elsewhere_log) = test_front::start(|_| Verdict::Accept).await;
        let control = upgrades_to(&format!("{base}/ws?role=agent&tid=t1")).expect("a host");
        let other = upgrades_to(&format!("{elsewhere}/ws?role=agent&tid=t1")).expect("a host");
        assert!(!control.has_changed().unwrap(), "nothing upgraded yet");

        let relay = Dial {
            url: format!("{base}/derp?role=agent&tid=t1"),
            credential: Credential::token("tok/en"),
        };
        let _relay = dial(&relay, PER_DIAL)
            .await
            .unwrap()
            .expect("the relay upgrades");
        assert!(
            control.has_changed().unwrap(),
            "the /derp upgrade tells the /ws loop of the same host and port"
        );
        assert!(!other.has_changed().unwrap(), "another port hears nothing");

        // The address cache's path: a name nothing but the cache answers.
        let local: std::net::SocketAddr = base.trim_start_matches("ws://").parse().unwrap();
        let hostport = format!("ctl-dns-p6.invalid:{}", local.port());
        tunnel_core::ctl_dns::remember(&hostport, &[local]);
        let named = upgrades_to(&format!("ws://{hostport}/ws")).unwrap();
        let _named_relay = connect(
            format!("ws://{hostport}/derp")
                .into_client_request()
                .unwrap(),
        )
        .await
        .expect("connects to the remembered address");
        assert!(
            named.has_changed().unwrap(),
            "the cache's path tells it too"
        );
    }

    /// FR-156 P2b1b — a control socket's address is its TCP peer, read off
    /// the connected stream, on both of `connect`'s paths: an address literal
    /// (`connect_async`'s own) and a name only the address cache answers. It
    /// is kept under the server's `host:port`, the key P6 counts upgrades by.
    #[tokio::test]
    async fn a_control_sockets_address_is_its_tcp_peer_on_both_paths() {
        use test_front::Verdict;
        let (base, _log) = test_front::start(|_| Verdict::Accept).await;
        let local: std::net::SocketAddr = base.trim_start_matches("ws://").parse().unwrap();

        let literal = format!("{base}/ws?role=agent&tid=t1");
        let (ws, _) = connect(literal.clone().into_client_request().unwrap())
            .await
            .expect("the address literal's path upgrades");
        assert_eq!(
            note_control_peer(&literal, &ws),
            Some((format!("127.0.0.1:{}", local.port()), local)),
            "the address literal's path"
        );

        let hostport = format!("ctl-dns-p2b1b.invalid:{}", local.port());
        tunnel_core::ctl_dns::remember(&hostport, &[local]);
        let named = format!("ws://{hostport}/ws?role=agent&tid=t1");
        let (ws, _) = connect(named.clone().into_client_request().unwrap())
            .await
            .expect("the address cache's path upgrades");
        assert_eq!(
            note_control_peer(&named, &ws),
            Some((hostport, local)),
            "the address cache's path"
        );
    }

    /// FR-22 P6 — only an opened socket shows the path works. A refusal (a
    /// 401, the load balancer's 502, a 503), a front that closes before it
    /// answers and a port nothing listens on tell no loop.
    #[tokio::test]
    async fn a_refusal_or_a_failed_dial_tells_no_loop() {
        use test_front::Verdict;
        for status in [401, 502, 503] {
            let (base, _log) = test_front::start(move |_| Verdict::Refuse(status, None)).await;
            let ear = upgrades_to(&format!("{base}/ws")).unwrap();
            assert_eq!(
                refused_with(dial(&control_dial(&base), PER_DIAL).await),
                status
            );
            assert!(!ear.has_changed().unwrap(), "{status}");
        }

        // A front that closes each connection before it answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let ear = upgrades_to(&format!("{base}/ws")).unwrap();
        let unanswered = dial(&control_dial(&base), PER_DIAL).await;
        assert!(matches!(unanswered, Ok(Err(_))), "no answer, no upgrade");
        assert!(
            !ear.has_changed().unwrap(),
            "a stream that ended unanswered"
        );

        // A port nothing listens on: the listener is gone with the statement.
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let base = format!("ws://{closed}");
        let ear = upgrades_to(&format!("{base}/ws")).unwrap();
        let refused = dial(&control_dial(&base), PER_DIAL).await;
        assert!(
            matches!(refused, Ok(Err(tungstenite::Error::Io(_)))),
            "a refused connect"
        );
        assert!(!ear.has_changed().unwrap(), "a refused connect");
    }
}
