//! Roomler patch (#4964): what turn's three receive loops do with a receive
//! error, the client's (`ClientInternal::listen`), the server's
//! (`Server::read_loop`) and an allocation's (`Allocation::packet_handler`),
//! and what the client's does with a datagram it cannot handle.
//!
//! On Windows an unconnected UDP socket reports an ICMP port-unreachable
//! drawn by a datagram it SENT as WSAECONNRESET (10054) on its NEXT receive,
//! an ICMP time-exceeded as WSAENETRESET (10052), and a datagram larger than
//! the buffer as WSAEMSGSIZE (10040). None is about the socket, which goes on
//! working; Linux and macOS never report the ICMP on an unconnected socket.
//! Upstream's loops ended on the first receive error of any kind: the client
//! then heard nothing more from its server, the server answered no one, and
//! the allocation relayed nothing.
//!
//! - On an OS UDP socket ([`is_os_udp_socket`]) each loop reads on past the
//!   errors in [`recv_error_is_transient`]. Each reports one packet that
//!   arrived, and the receive that reports it consumes it, so the loop turns
//!   once per packet that arrived, as it does for data.
//! - Any other conn ends the loop on any receive error, as upstream's did.
//!   The TURNS/TCP adapter (the workspace's `tcp-turn-conn`) is one: its
//!   errors report the connection, and every later receive would report the
//!   same again, so reading on would spin.
//! - An error outside the set ends the loop, said once at WARN on an OS
//!   socket, at DEBUG on any other conn.
//! - The client's loop drops a datagram it cannot handle (a `handle_inbound`
//!   error: a STUN request, a malformed message, ChannelData on a channel it
//!   never bound) and reads on, on any conn. Upstream's ended there too.
//!
//! What a loop reads past or drops it says at WARN the first time, then each
//! of the first [`READ_PAST_SAID`] in a row with no good datagram between
//! them at DEBUG, and the rest of such a run not at all: never a line per
//! datagram at WARN. The first of a run that starts more than
//! [`WARN_AGAIN_AFTER`] after the loop's last WARN goes out at WARN again.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use util::Conn;

/// The errors (or dropped datagrams) in a row with no good datagram between
/// them that a loop says at DEBUG, each.
pub(crate) const READ_PAST_SAID: u32 = 64;

/// How long after a loop's last WARN the first of a new run goes out at WARN
/// again. A loop lives as long as its socket, the loopback TURN host's server
/// for days, and the daemon's default filter drops DEBUG: without it, every
/// incident after a loop's first would go unseen.
pub(crate) const WARN_AGAIN_AFTER: Duration = Duration::from_secs(60 * 60);

/// What a loop says about one more error read past, or datagram dropped.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Saying {
    /// The first in this loop, at WARN.
    Warn,
    /// One of the first [`READ_PAST_SAID`] of a run, at DEBUG.
    Debug,
    /// Nothing.
    Quiet,
}

/// How much a loop has said: the first at WARN, then [`READ_PAST_SAID`] of a
/// run at DEBUG, and the first of a run at WARN again once the last WARN is
/// more than [`WARN_AGAIN_AFTER`] old.
#[derive(Debug, Default)]
pub(crate) struct Said {
    /// When the loop last said one at WARN; `None` before the first.
    told: Option<Instant>,
    run: u32,
}

impl Said {
    /// One more in a row.
    pub(crate) fn one(&mut self) -> Saying {
        self.one_with(Instant::now)
    }

    /// [`Said::one`], reading the clock `now` only at the first of a run, so a
    /// run's later errors read none. The last WARN's age is checked when a run
    /// starts, not when the run before it ended: checked at the end, a run
    /// that ended within the hour of its WARN would leave the first incident
    /// after the hour at DEBUG.
    pub(crate) fn one_with(&mut self, now: impl FnOnce() -> Instant) -> Saying {
        self.run = self.run.saturating_add(1);
        if self.run == 1 {
            let now = now();
            if self
                .told
                .is_none_or(|at| now.saturating_duration_since(at) > WARN_AGAIN_AFTER)
            {
                self.told = Some(now);
                return Saying::Warn;
            }
        }
        if self.run <= READ_PAST_SAID {
            Saying::Debug
        } else {
            Saying::Quiet
        }
    }

    /// A good datagram came: a run is over. No clock is read here, which
    /// every datagram calls.
    pub(crate) fn reset(&mut self) {
        self.run = 0;
    }
}

/// What a loop does with its receive errors.
pub(crate) struct ReadPast {
    /// The loop's conn is an OS UDP socket.
    reads_on: bool,
    said: Said,
}

impl ReadPast {
    pub(crate) fn new(conn: &(dyn Conn + Send + Sync)) -> Self {
        Self {
            reads_on: is_os_udp_socket(conn),
            said: Said::default(),
        }
    }

    /// A datagram came: a run of errors is over.
    pub(crate) fn datagram(&mut self) {
        self.said.reset();
    }

    /// `true` to read on past `err`, `false` to end the loop, which `who`
    /// names in what it says.
    pub(crate) fn read_on(&mut self, err: &util::Error, who: &str) -> bool {
        if !self.reads_on {
            log::debug!("{who}: the read loop ends on a receive error: {err}");
            return false;
        }
        if !recv_error_is_transient(err) {
            log::warn!("{who}: the read loop ends on a receive error: {err}");
            return false;
        }
        match self.said.one() {
            Saying::Warn => log::warn!(
                "{who}: read past a receive error that reports an earlier \
                 datagram (an ICMP message, or one too long for the buffer), \
                 not the socket: {err}; more such at DEBUG"
            ),
            Saying::Debug => log::debug!("{who}: read past a receive error: {err}"),
            Saying::Quiet => {}
        }
        true
    }
}

/// What the client's loop does with a datagram it cannot handle: it drops it
/// and reads on.
#[derive(Debug, Default)]
pub(crate) struct Unhandled {
    said: Said,
}

impl Unhandled {
    /// The client handled a datagram: a run is over.
    pub(crate) fn handled(&mut self) {
        self.said.reset();
    }

    /// The client dropped the datagram from `from`, which it could not handle.
    pub(crate) fn dropped(&mut self, err: &crate::Error, from: SocketAddr) {
        match self.said.one() {
            Saying::Warn => log::warn!(
                "turn client: dropped a datagram from {from} it cannot handle, \
                 and reads on: {err}; more such at DEBUG"
            ),
            Saying::Debug => log::debug!("turn client: dropped a datagram from {from}: {err}"),
            Saying::Quiet => {}
        }
    }
}

/// The conn is an OS UDP socket, tokio's: what `util`'s `Net` binds outside
/// a virtual net (the relay candidates webrtc-ice gathers over UDP, and an
/// allocation's relay socket) and what tunnel-core gives its TURN client. Any
/// other conn reports its own state in a receive error.
pub(crate) fn is_os_udp_socket(conn: &(dyn Conn + Send + Sync)) -> bool {
    conn.as_any().is::<tokio::net::UdpSocket>()
}

/// A receive error that reports an EARLIER datagram, not the socket. Each is
/// one packet that arrived, and the receive that reports it consumes it:
/// - `ConnectionReset`: Windows' WSAECONNRESET (10054), an ICMP
///   port-unreachable;
/// - WSAENETRESET (10052): an ICMP time-exceeded (TTL expired), which std
///   reads as `Uncategorized`, hence the raw code. On Windows 11 each send
///   with TTL 1 drew one 10052, which the receive that reported it consumed;
/// - WSAEMSGSIZE (10040): a datagram larger than the buffer, whose rest is
///   dropped (`Uncategorized` too);
/// - `ConnectionRefused` (Linux and macOS report an ICMP so, on a connected
///   socket only), `Interrupted` and `WouldBlock`.
///
/// The same set stands in two places this crate cannot depend on, each a
/// `recv_error_is_transient` too: the overlay's receive loops', in
/// `crates/tunnel-core/src/overlay/udp_recv.rs`, and the ICE candidates'
/// readers', in `crates/vendored/webrtc-ice/src/agent/agent_internal.rs`.
/// Change the three together.
pub(crate) fn recv_error_is_transient(err: &util::Error) -> bool {
    let util::Error::Io(io_err) = err else {
        return false;
    };
    let e = &io_err.0;
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    ) || matches!(e.raw_os_error(), Some(10040 | 10052))
}
