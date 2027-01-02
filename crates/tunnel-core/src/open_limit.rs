// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5459 — how long a `webrtc-dc-v1` session waits for its channels.
//!
//! Two limits lie around ONE wait. The whole of it, from the offer on, has
//! [`PEER_READY_TIMEOUT`]. The second runs only while ICE is connected: then
//! the path to the exit is up, and a session that is still not open has lost
//! something that nobody sends again. The known case is the last packet of the
//! DTLS handshake (`webrtc-dtls` 0.11.0 sends it once).
//!
//! The first attempt of a flow has the short limit, and each later one has the
//! whole wait, so a network that is only slow still connects
//! ([`after_failures`]). How the attempts are spaced is the caller's, as before.
//!
//! An attempt given up here ends as any failed one does: the driver returns,
//! `TunnelPeer`'s drop closes the peer, and `TerminateOnDrop` tells the exit.

use std::future::Future;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bson::oid::ObjectId;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::warn;

use crate::driver::PEER_READY_TIMEOUT;
use crate::transport::webrtc_dc::{PeerError, TunnelPeer};

/// How long the first attempt may take once ICE is connected.
///
/// Measured between two real peers, from ICE connected to the pool open, the
/// worst of 8 runs each. A packet of data is lost at SCTP's own handshake, which
/// waits 3 s and then 6 s before it asks again. DTLS asks once a second.
///
/// | Round trip | nothing lost | two DTLS flights | one packet of data | two |
/// |---|---|---|---|---|
/// | 2 ms | 0.1 s | 2.1 s | 3.1 s | 10.1 s |
/// | 200 ms | 0.9 s | 2.9 s | 3.9 s | 9.9 s |
/// | 600 ms | 2.5 s | 4.5 s | 5.5 s | **11.5 s** |
/// | 1,200 ms | 4.9 s | 6.9 s | 7.9 s | 13.9 s |
///
/// 12 s is above every healthy open up to 600 ms. ⚠️ Shorten it only together
/// with SCTP's first wait (`RTO_INITIAL`, 3 s, in
/// `crates/vendored/webrtc-sctp/src/timer/rtx_timer.rs`): that wait makes the
/// last column, not DTLS. The one cell above 12 s has the whole wait at its
/// second attempt.
pub const FIRST_AFTER_ICE: Duration = Duration::from_secs(12);

/// The limit of every later attempt: the whole wait, so that it ends as it did
/// before there was a second limit.
pub const LATER_AFTER_ICE: Duration = PEER_READY_TIMEOUT;

/// The limit of a flow's next attempt, after `failures` in a row since it last
/// served. The one place that says which attempt has the short limit: the
/// daemon's flows and the command-line client both ask here.
pub fn after_failures(failures: u32) -> Duration {
    if failures == 0 {
        FIRST_AFTER_ICE
    } else {
        LATER_AFTER_ICE
    }
}

/// Why a pool did not open.
#[derive(Debug)]
enum NotOpen {
    /// Its channels went before they were open.
    Pool(PeerError),
    /// [`PEER_READY_TIMEOUT`] ran out.
    Whole,
    /// ICE has been connected for this long, which is past its limit.
    AfterIce(Duration),
}

/// Wait for `open`, the pool, within both limits: one deadline, worked out anew
/// whenever ICE connects or loses its path. While the path is down the clock of
/// the second limit does not run, and it starts at zero when the path is back.
async fn pool_open(
    open: impl Future<Output = Result<(), PeerError>>,
    mut ice: watch::Receiver<Option<Instant>>,
    after_ice: Duration,
) -> Result<(), NotOpen> {
    let whole = Instant::now() + PEER_READY_TIMEOUT;
    tokio::pin!(open);
    loop {
        let since = *ice.borrow_and_update();
        let cut = since.filter(|&since| since + after_ice < whole);
        tokio::select! {
            // A pool that opens as its time runs out is open, and a path that
            // is lost then is not one that is up.
            biased;
            opened = &mut open => return opened.map_err(NotOpen::Pool),
            Ok(()) = ice.changed() => {}
            () = tokio::time::sleep_until(cut.map_or(whole, |since| since + after_ice)) => {
                return Err(match cut {
                    Some(since) => NotOpen::AfterIce(since.elapsed()),
                    None => NotOpen::Whole,
                });
            }
        }
    }
}

/// Wait until every channel of `peer`'s pool is open. `ice` is the peer's
/// [`TunnelPeer::watch_ice`], taken before the handshake.
///
/// ⚠️ Once per peer: `wait_pool_open` counts the channels from its call on, so a
/// second call waits for good on one that is open already.
pub(crate) async fn wait(
    peer: &TunnelPeer,
    ice: watch::Receiver<Option<Instant>>,
    session_id: ObjectId,
    after_ice: Duration,
) -> Result<()> {
    let error = match pool_open(peer.wait_pool_open(), ice, after_ice).await {
        Ok(()) => return Ok(()),
        Err(NotOpen::Pool(e)) => return Err(e).context("DC pool open failed"),
        Err(NotOpen::Whole) => anyhow!("deadline has elapsed"),
        Err(NotOpen::AfterIce(connected)) => {
            let sctp = peer.peer_connection().sctp();
            // One line for each attempt this limit ends, and none for the whole
            // wait's end: it is counted by itself. `dtls=connected
            // sctp=connecting` is the last flight lost, or three packets of
            // data in a row; the client cannot tell the two apart.
            warn!(
                %session_id,
                ice_connected_ms = connected.as_millis() as u64,
                limit_ms = after_ice.as_millis() as u64,
                dtls = %sctp.transport().state(),
                sctp = %sctp.state(),
                "ICE is connected but the data channels did not open in time; giving this attempt up"
            );
            anyhow!("not open {after_ice:?} after ICE connected")
        }
    };
    Err(error.context("waiting for DC pool to open"))
}

#[cfg(test)]
mod tests;
