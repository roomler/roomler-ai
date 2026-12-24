//! Roomler patch (#2781): what each TURN URL of a gather came to.
//!
//! The relay gather says it in log lines, one a URL. A caller that has to tell
//! a network that lets no relay through from one that is slow needs the same
//! facts as values, while the gather still runs: a TCP connect a firewall
//! swallows keeps it from completing for longer than a viewer waits. The
//! caller hands [`RelayReport`] in through `AgentConfig::relay_report` and
//! reads [`RelayReport::tries`] when it likes. Without one the agent keeps its
//! own, which nobody reads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard, PoisonError};

use tcp_turn_conn::TlsSeen;

use crate::url::ProtoType;

/// How far one TURN URL's allocation got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayStep {
    /// Its name, its socket or its TLS connection is still in the making.
    Connecting,
    /// The allocation is asked for, and neither answered nor given up.
    Asking,
    /// The server gave a relay address.
    Allocated,
    /// Every try went unanswered.
    NoAnswer,
    /// The far end closed the TLS stream before it answered.
    Closed,
    /// The TCP connect was refused, or ran out.
    Unreachable,
    /// The TCP connect stood and the TLS handshake failed.
    TlsFailed,
    /// The server answered, and gave no relay.
    Refused,
    /// This host asked nobody: a name that did not resolve, a socket that did
    /// not bind or send, a URL this build has no road for.
    NotAsked,
}

/// One TURN URL of the gather. It names no server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayTry {
    pub proto: ProtoType,
    pub step: RelayStep,
}

/// What every TURN URL of an agent's gather came to so far.
#[derive(Debug, Default)]
pub struct RelayReport {
    tries: SyncMutex<Vec<RelayTry>>,
    said_tls: AtomicBool,
}

impl RelayReport {
    /// One entry a TURN URL, in the order the gather took them up. Empty until
    /// the gather starts.
    pub fn tries(&self) -> Vec<RelayTry> {
        self.locked().clone()
    }

    fn locked(&self) -> MutexGuard<'_, Vec<RelayTry>> {
        self.tries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn begin(self: &Arc<Self>, proto: ProtoType) -> RelayAttempt {
        let mut tries = self.locked();
        tries.push(RelayTry {
            proto,
            step: RelayStep::Connecting,
        });
        RelayAttempt {
            at: tries.len() - 1,
            report: Arc::clone(self),
        }
    }

    /// What a TLS stream that carried no allocation showed, once an agent: the
    /// second URL on the same network shows the same, and so does each retry.
    pub(crate) fn tls_line(&self, seen: &TlsSeen) -> Option<String> {
        if self.said_tls.swap(true, Ordering::Relaxed) {
            return None;
        }
        let issuer = seen.issuer.as_deref().unwrap_or("an issuer it did not name");
        Some(match seen.closed_after {
            Some(after) => format!(
                "the certificate it saw was issued by \"{issuer}\", and the stream closed {} ms after the TLS handshake",
                after.as_millis()
            ),
            None => format!(
                "the certificate it saw was issued by \"{issuer}\", and the stream stayed open"
            ),
        })
    }
}

/// One URL's entry, held by the task that gathers it.
pub(crate) struct RelayAttempt {
    report: Arc<RelayReport>,
    at: usize,
}

impl RelayAttempt {
    pub(crate) fn came_to(&self, step: RelayStep) {
        if let Some(entry) = self.report.locked().get_mut(self.at) {
            entry.step = step;
        }
    }
}

/// A task that ended before it asked says so: every early return of the gather
/// ends here.
impl Drop for RelayAttempt {
    fn drop(&mut self) {
        if let Some(entry) = self.report.locked().get_mut(self.at) {
            if entry.step == RelayStep::Connecting {
                entry.step = RelayStep::NotAsked;
            }
        }
    }
}

/// A TCP connect that failed: did the network stop it, or did this host never
/// ask? A name that does not resolve has no kind of its own.
pub(crate) fn connect_failed(err: &std::io::Error) -> RelayStep {
    use std::io::ErrorKind as K;
    match err.kind() {
        K::ConnectionRefused
        | K::ConnectionReset
        | K::ConnectionAborted
        | K::TimedOut
        | K::HostUnreachable
        | K::NetworkUnreachable
        | K::PermissionDenied => RelayStep::Unreachable,
        _ => RelayStep::NotAsked,
    }
}

/// An allocation that failed: what it came to, and the words for the log.
/// `tls`: what its TLS stream showed, where it had one.
pub(crate) fn allocation_failed(err: &turn::Error, tls: Option<&TlsSeen>) -> (RelayStep, String) {
    if tls.is_some_and(|seen| seen.closed_after.is_some()) {
        return (
            RelayStep::Closed,
            "no answer, the far end closed the stream".to_owned(),
        );
    }
    match err {
        turn::Error::ErrAllRetransmissionsFailed => {
            (RelayStep::NoAnswer, "no answer to any try".to_owned())
        }
        // This host's own network stack refused the send.
        turn::Error::Io(_) | turn::Error::Util(_) => (RelayStep::NotAsked, err.to_string()),
        _ => (RelayStep::Refused, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn seen(closed_ms: Option<u64>) -> TlsSeen {
        TlsSeen {
            issuer: Some("CN=Example Inspection CA".to_owned()),
            closed_after: closed_ms.map(Duration::from_millis),
        }
    }

    #[test]
    fn a_failed_allocation_is_named_for_what_happened() {
        let none = turn::Error::ErrAllRetransmissionsFailed;
        let refused = turn::Error::Other("Allocate error response (error 401: Unauthorized)".into());
        let step = |err, tls: Option<TlsSeen>| allocation_failed(err, tls.as_ref()).0;
        assert_eq!(step(&none, None), RelayStep::NoAnswer);
        assert_eq!(step(&none, Some(seen(None))), RelayStep::NoAnswer);
        assert_eq!(step(&none, Some(seen(Some(12)))), RelayStep::Closed);
        let unsent = turn::Error::Util(util::Error::Other("no route".into()));
        assert_eq!(step(&unsent, None), RelayStep::NotAsked);
        assert_eq!(step(&refused, None), RelayStep::Refused);
        assert_eq!(step(&refused, Some(seen(None))), RelayStep::Refused);
    }

    #[test]
    fn a_name_that_does_not_resolve_is_not_a_network_that_blocks() {
        use std::io::{Error, ErrorKind};
        assert_eq!(connect_failed(&ErrorKind::TimedOut.into()), RelayStep::Unreachable);
        assert_eq!(connect_failed(&ErrorKind::ConnectionRefused.into()), RelayStep::Unreachable);
        assert_eq!(connect_failed(&Error::other("no such host")), RelayStep::NotAsked);
    }

    #[test]
    fn a_task_that_ends_early_asked_nobody() {
        let report = Arc::new(RelayReport::default());
        let (first, second) = (report.begin(ProtoType::Udp), report.begin(ProtoType::Tcp));
        second.came_to(RelayStep::Closed);
        drop((first, second));
        let steps: Vec<_> = report.tries().iter().map(|t| (t.proto, t.step)).collect();
        assert_eq!(
            steps,
            [(ProtoType::Udp, RelayStep::NotAsked), (ProtoType::Tcp, RelayStep::Closed)]
        );
    }

    #[test]
    fn the_tls_line_is_said_once_and_names_the_issuer_and_the_close() {
        let report = RelayReport::default();
        let line = report.tls_line(&seen(Some(12))).expect("the first is said");
        assert!(line.contains("CN=Example Inspection CA"), "{line}");
        assert!(line.contains("closed 12 ms after the TLS handshake"), "{line}");
        assert_eq!(report.tls_line(&seen(Some(9))), None);
        let open = RelayReport::default().tls_line(&seen(None)).expect("another agent's own");
        assert!(open.contains("stayed open"), "{open}");
    }
}
