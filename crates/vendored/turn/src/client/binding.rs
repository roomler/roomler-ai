#[cfg(test)]
mod binding_test;

use std::collections::HashMap;
use std::net::SocketAddr;

use tokio::time::{Duration, Instant};

use crate::Error;

//  Channel number:
//    0x4000 through 0x7FFF: These values are the allowed channel
//    numbers (16,383 possible values).
const MIN_CHANNEL_NUMBER: u16 = 0x4000;
const MAX_CHANNEL_NUMBER: u16 = 0x7fff;

/// Roomler patch (#4971): how long after a failed bind a send may try the
/// next. The wait doubles with each failure in a row, up to the maximum: a
/// server that refuses is asked once a minute, and a path that comes back has
/// its channel within one.
const BIND_RETRY_FIRST: Duration = Duration::from_secs(2);
const BIND_RETRY_MAX: Duration = Duration::from_secs(60);

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum BindingState {
    Idle,
    Request,
    Ready,
    Refresh,
    Failed,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Binding {
    pub(crate) number: u16,
    pub(crate) st: BindingState,
    pub(crate) addr: SocketAddr,
    pub(crate) refreshed_at: Instant,
    /// Roomler patch (#4971): the binds that failed in a row, and when the
    /// last one did.
    pub(crate) failures: u32,
    pub(crate) failed_at: Instant,
}

impl Binding {
    /// Roomler patch (#4971): a bind for this channel failed, its first or its
    /// refresh. The channel stays this peer's: the server may still hold it,
    /// and then sends the peer's data on it and refuses the peer another.
    ///
    /// The first failure in a row is logged, and the bind that ends them, both
    /// at WARN and from this module: the agent's filter drops relay_conn.rs's
    /// warnings, which a relay gone for good repeats, and keeps these.
    pub(crate) fn bind_failed(&mut self, now: Instant, err: &Error) {
        self.st = BindingState::Failed;
        self.failures = self.failures.saturating_add(1);
        self.failed_at = now;
        if self.failures == 1 {
            log::warn!(
                "channel {:#06x} to {}: the bind failed ({err}); its data goes in Send indications until one succeeds",
                self.number,
                self.addr
            );
        }
    }

    /// Roomler patch (#4971): the server bound this channel.
    pub(crate) fn bound(&mut self, now: Instant) {
        if self.failures > 0 {
            log::warn!(
                "channel {:#06x} to {}: bound again after {} failed binds",
                self.number,
                self.addr,
                self.failures
            );
        }
        self.st = BindingState::Ready;
        self.failures = 0;
        self.refreshed_at = now;
    }

    /// Roomler patch (#4971): whether a send now asks the server for this
    /// channel: its first, or again once the wait after a failure is over.
    pub(crate) fn bind_is_due(&self, now: Instant) -> bool {
        match self.st {
            BindingState::Idle => true,
            BindingState::Failed => {
                let doublings = self.failures.saturating_sub(1).min(5);
                let wait = (BIND_RETRY_FIRST * (1 << doublings)).min(BIND_RETRY_MAX);
                now.saturating_duration_since(self.failed_at) >= wait
            }
            _ => false,
        }
    }

    pub(crate) fn set_state(&mut self, state: BindingState) {
        //atomic.StoreInt32((*int32)(&b.st), int32(state))
        self.st = state;
    }

    pub(crate) fn state(&self) -> BindingState {
        //return BindingState(atomic.LoadInt32((*int32)(&b.st)))
        self.st
    }

    pub(crate) fn set_refreshed_at(&mut self, at: Instant) {
        self.refreshed_at = at;
    }

    pub(crate) fn refreshed_at(&self) -> Instant {
        self.refreshed_at
    }
}
/// Thread-safe Binding map.
#[derive(Default)]
pub(crate) struct BindingManager {
    chan_map: HashMap<u16, String>,
    addr_map: HashMap<String, Binding>,
    next: u16,
    /// Roomler patch (#4971): the client was closed.
    closed: bool,
}

impl BindingManager {
    pub(crate) fn new() -> Self {
        BindingManager {
            chan_map: HashMap::new(),
            addr_map: HashMap::new(),
            next: MIN_CHANNEL_NUMBER,
            closed: false,
        }
    }

    /// Roomler patch (#4971): the client closes, and its channels go with it.
    pub(crate) fn close(&mut self) {
        self.closed = true;
    }

    /// Roomler patch (#4971): a bind for `addr`'s channel ended with `err`.
    /// Whether that is a failure: it is none once the client was closed,
    /// whatever the error, for no data is left to go another way. A bind the
    /// close cut ends as a closed transaction, and one that started beside
    /// the close as a request no one answered.
    pub(crate) fn bind_failed(&mut self, addr: &SocketAddr, now: Instant, err: &Error) -> bool {
        if self.closed {
            log::debug!("the client closed before the bind for {addr} was answered ({err})");
            return false;
        }
        if let Some(b) = self.get_by_addr(addr) {
            b.bind_failed(now, err);
        }
        true
    }

    pub(crate) fn assign_channel_number(&mut self) -> u16 {
        let n = self.next;
        if self.next == MAX_CHANNEL_NUMBER {
            self.next = MIN_CHANNEL_NUMBER;
        } else {
            self.next += 1;
        }
        n
    }

    pub(crate) fn create(&mut self, addr: SocketAddr) -> Option<&Binding> {
        let b = Binding {
            number: self.assign_channel_number(),
            st: BindingState::Idle,
            addr,
            refreshed_at: Instant::now(),
            failures: 0,
            failed_at: Instant::now(),
        };

        self.chan_map.insert(b.number, b.addr.to_string());
        self.addr_map.insert(b.addr.to_string(), b);
        self.addr_map.get(&addr.to_string())
    }

    pub(crate) fn find_by_addr(&self, addr: &SocketAddr) -> Option<&Binding> {
        self.addr_map.get(&addr.to_string())
    }

    pub(crate) fn get_by_addr(&mut self, addr: &SocketAddr) -> Option<&mut Binding> {
        self.addr_map.get_mut(&addr.to_string())
    }

    pub(crate) fn find_by_number(&self, number: u16) -> Option<&Binding> {
        if let Some(s) = self.chan_map.get(&number) {
            self.addr_map.get(s)
        } else {
            None
        }
    }

    pub(crate) fn get_by_number(&mut self, number: u16) -> Option<&mut Binding> {
        if let Some(s) = self.chan_map.get(&number) {
            self.addr_map.get_mut(s)
        } else {
            None
        }
    }

    pub(crate) fn delete_by_addr(&mut self, addr: &SocketAddr) -> bool {
        if let Some(b) = self.addr_map.remove(&addr.to_string()) {
            self.chan_map.remove(&b.number);
            true
        } else {
            false
        }
    }

    pub(crate) fn delete_by_number(&mut self, number: u16) -> bool {
        if let Some(s) = self.chan_map.remove(&number) {
            self.addr_map.remove(&s);
            true
        } else {
            false
        }
    }

    pub(crate) fn size(&self) -> usize {
        self.addr_map.len()
    }
}
