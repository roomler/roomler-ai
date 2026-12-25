// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2781 — a session no network path can carry ends by name.
//!
//! On a network that drops UDP and opens TLS up, a device allocates no relay,
//! learns no address from a STUN server, and by its default policy keeps
//! remote desktop off the mesh. No candidate pair can form. The viewer used to
//! give the attempt up after 15 s and ask again, for good, and neither end
//! said why. The device has the facts before that:
//!
//! | fact | read from |
//! |---|---|
//! | what each TURN URL came to | the relay gather's [`RelayReport`] |
//! | an address a STUN server saw, a pair whose check was answered | the peer's stats |
//! | the mesh, by the device's policy and `auto`'s decision | the session's [`RcOverlay`] |
//!
//! [`verdict`] reads them once every TURN URL had its time. On [`Verdict::NoPath`]
//! the device ends the session as `error` naming [`LIMIT_NO_PATH_MESH_OFF`] or
//! [`LIMIT_NO_PATH`], which the viewer says in words. The words hold no address
//! and no name of a network. The rest is in the device's log, in one line a
//! session.
//!
//! Anything less than that leaves the session as it was: a relay that stands,
//! a server that answered, an address a STUN server saw, a road this host never
//! got to ask on. Those can change by the next try, or are not the network's
//! doing.
//!
//! The gather asks each URL once, so a verdict is about one moment: a route
//! that drops for its eight seconds reads the same as a network that blocks.
//! The viewer allows for that. It asks again after the first verdict, and a
//! session that once connected is never given up (`noPathRetryMs`,
//! `ui/src/composables/useRemoteControl.ts`). `docs/remote-control.md` §11.7.1.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use roomler_ai_remote_control::models::EndReason;
use roomler_ai_remote_control::signaling::{ClientMsg, LIMIT_NO_PATH, LIMIT_NO_PATH_MESH_OFF};
use tokio::sync::mpsc;
use tracing::warn;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice::agent::relay_report::{RelayReport, RelayStep, RelayTry};
use webrtc::ice::candidate::{CandidatePairState, CandidateType};
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::stats::StatsReportType;

use crate::rc_overlay::RcOverlay;

/// A TURN allocation nobody answers makes its seven tries in 7.8 s.
const EARLIEST: Duration = Duration::from_secs(8);
/// The viewer gives an attempt up 15 s after `rc:ready` (`RC_SIGNALING_TIMEOUT_MS`),
/// before this device even has the offer, and must hear of the end first. A TCP
/// connect a firewall swallows runs for 21 s and more: it is not waited for.
const LATEST: Duration = Duration::from_secs(11);
const TICK: Duration = Duration::from_millis(500);

/// What the session has to show after `waited`.
#[derive(Debug, Clone, Copy)]
struct Facts<'a> {
    waited: Duration,
    relays: &'a [RelayTry],
    /// A STUN server saw an address of this device: UDP goes out.
    reflexive: bool,
    /// A pair's check was answered, or the pair is nominated.
    a_pair_works: bool,
    /// The session may use the mesh.
    mesh_allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Not yet.
    Wait,
    /// Some path may carry it yet, or the network is not what stops it.
    Leave,
    NoPath,
}

fn verdict(f: &Facts) -> Verdict {
    use RelayStep as S;
    let any = |steps: &[RelayStep]| f.relays.iter().any(|r| steps.contains(&r.step));
    // A road this host never got to ask on is not known to be shut, and may be
    // the one that works: TURN over TLS on a network that drops UDP for good.
    if f.a_pair_works || f.reflexive || any(&[S::Allocated, S::Refused, S::NotAsked]) {
        return Verdict::Leave;
    }
    // The mesh's own first handshake may still be on its way.
    let open = f.mesh_allowed || any(&[S::Connecting, S::Asking]);
    if f.waited < EARLIEST || (f.waited < LATEST && open) {
        return Verdict::Wait;
    }
    // Every road is shut, on the word of at least one that was asked: a
    // connection still in the making may be a name still looked up. A server
    // asked late may still answer.
    let shut = any(&[S::NoAnswer, S::Closed, S::Unreachable, S::TlsFailed]);
    if shut && !any(&[S::Asking]) {
        Verdict::NoPath
    } else {
        Verdict::Leave
    }
}

/// The word that ends the session: whether the device's own policy is what
/// keeps the last road shut, since only then is changing it the way out.
fn word(overlay: &RcOverlay) -> &'static str {
    if overlay.allow {
        LIMIT_NO_PATH
    } else {
        LIMIT_NO_PATH_MESH_OFF
    }
}

/// `udp no answer, tcp closed`: the relays' ends, for the log.
struct Ends<'a>(&'a [RelayTry]);

impl fmt::Display for Ends<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, r) in self.0.iter().enumerate() {
            let step = match r.step {
                RelayStep::Connecting => "no connection yet",
                RelayStep::Asking => "asked",
                RelayStep::Allocated => "allocated",
                RelayStep::NoAnswer => "no answer",
                RelayStep::Closed => "closed by the far end",
                RelayStep::Unreachable => "unreachable",
                RelayStep::TlsFailed => "TLS failed",
                RelayStep::Refused => "refused",
                RelayStep::NotAsked => "not asked",
                RelayStep::Unsupported => "no road for it",
            };
            write!(f, "{}{} {step}", if i == 0 { "" } else { ", " }, r.proto)?;
        }
        Ok(())
    }
}

/// The report this session's relay gather writes, set on its engine.
pub(super) fn report_into(setting: &mut SettingEngine) -> Arc<RelayReport> {
    let report = Arc::new(RelayReport::default());
    setting.set_ice_relay_report(report.clone());
    report
}

/// Watches the session's opening and ends it on [`Verdict::NoPath`], through
/// the road the stuck-session watchdog takes, whose switch
/// (`ROOMLERD_SESSION_WATCHDOG=0`) turns this off too. Holds the peer weakly.
pub(super) fn watch(
    pc: &Arc<RTCPeerConnection>,
    session_id: bson::oid::ObjectId,
    relays: Arc<RelayReport>,
    overlay: RcOverlay,
    tx: mpsc::Sender<ClientMsg>,
) {
    if matches!(
        tunnel_core::env::node_env("SESSION_WATCHDOG").as_deref(),
        Some("0") | Some("false")
    ) {
        return;
    }
    let pc = Arc::downgrade(pc);
    let built = Instant::now();
    tokio::spawn(async move {
        // The gather's start: the clock of the relays' tries.
        let mut started: Option<Instant> = None;
        loop {
            tokio::time::sleep(TICK).await;
            let Some(pc) = pc.upgrade() else { return };
            if !matches!(
                pc.connection_state(),
                RTCPeerConnectionState::New | RTCPeerConnectionState::Connecting
            ) {
                return;
            }
            let tries = relays.tries();
            if tries.is_empty() {
                // No TURN server for this session, or no answer made yet.
                if built.elapsed() >= LATEST {
                    return;
                }
                continue;
            }
            let waited = started.get_or_insert_with(Instant::now).elapsed();
            if waited < EARLIEST {
                continue;
            }
            let (reflexive, a_pair_works) = seen(&pc).await;
            match verdict(&Facts {
                waited,
                relays: &tries,
                reflexive,
                a_pair_works,
                mesh_allowed: overlay.allow,
            }) {
                Verdict::Wait => continue,
                Verdict::Leave => return,
                Verdict::NoPath => {}
            }
            let limit = word(&overlay);
            // FR-33: the viewer is on this LAN, and a VPN has taken the LAN.
            let lan = super::lan_capture_reason(&pc, true).await;
            warn!(
                session = %session_id,
                relays = %Ends(&tries),
                server_reflexive = "none",
                lan = lan.unwrap_or("-"),
                overlay = overlay.describe(),
                waited_ms = waited.as_millis() as u64,
                limit,
                "rc ICE: no network path can carry this session, ending it (#2781)"
            );
            let end = ClientMsg::Terminate {
                session_id,
                reason: EndReason::Error,
                limit: Some(limit.to_string()),
            };
            if let Err(e) = tx.send(end).await {
                warn!(session = %session_id, %e, "rc ICE: the end of a session with no path was not sent");
            }
            return;
        }
    });
}

/// Whether a STUN server saw an address of this device, and whether any pair
/// works.
async fn seen(pc: &RTCPeerConnection) -> (bool, bool) {
    let (mut reflexive, mut a_pair_works) = (false, false);
    for report in pc.get_stats().await.reports.values() {
        match report {
            StatsReportType::LocalCandidate(c) => {
                reflexive |= c.candidate_type == CandidateType::ServerReflexive;
            }
            StatsReportType::CandidatePair(p) => {
                a_pair_works |= p.nominated || p.state == CandidatePairState::Succeeded;
            }
            _ => {}
        }
    }
    (reflexive, a_pair_works)
}

#[cfg(test)]
mod tests {
    use webrtc::ice::url::ProtoType;

    use super::*;

    fn tries(steps: &[(ProtoType, RelayStep)]) -> Vec<RelayTry> {
        steps
            .iter()
            .map(|&(proto, step)| RelayTry { proto, step })
            .collect()
    }

    /// The network of #2781: UDP dropped, TCP 5349 swallowed, 443 closed after
    /// the TLS handshake.
    fn blocked() -> Vec<RelayTry> {
        tries(&[
            (ProtoType::Udp, RelayStep::NoAnswer),
            (ProtoType::Udp, RelayStep::NoAnswer),
            (ProtoType::Tcp, RelayStep::Connecting),
            (ProtoType::Tcp, RelayStep::Closed),
        ])
    }

    fn at(secs: u64, relays: &[RelayTry]) -> Facts<'_> {
        Facts {
            waited: Duration::from_secs(secs),
            relays,
            reflexive: false,
            a_pair_works: false,
            mesh_allowed: false,
        }
    }

    #[test]
    fn a_network_that_lets_nothing_through_has_no_path() {
        let relays = blocked();
        assert_eq!(verdict(&at(7, &relays)), Verdict::Wait);
        // The connect to 5349 still runs: it has until LATEST.
        assert_eq!(verdict(&at(9, &relays)), Verdict::Wait);
        assert_eq!(verdict(&at(11, &relays)), Verdict::NoPath);
        // Every URL settled: said at once.
        let settled = tries(&[
            (ProtoType::Udp, RelayStep::NoAnswer),
            (ProtoType::Tcp, RelayStep::Unreachable),
        ]);
        assert_eq!(verdict(&at(8, &settled)), Verdict::NoPath);
    }

    #[test]
    fn the_mesh_gets_the_whole_wait_where_it_is_allowed() {
        let relays = tries(&[(ProtoType::Udp, RelayStep::NoAnswer)]);
        let on = |secs| Facts {
            mesh_allowed: true,
            ..at(secs, &relays)
        };
        assert_eq!(verdict(&on(10)), Verdict::Wait);
        assert_eq!(verdict(&on(11)), Verdict::NoPath);
    }

    /// One fact that a path may be there, or that the network is not what
    /// stops it, and the session is left as it was.
    #[test]
    fn anything_less_leaves_the_session_alone() {
        let blocked = blocked();
        let with = |step| {
            let mut relays = blocked.clone();
            relays.push(RelayTry {
                proto: ProtoType::Udp,
                step,
            });
            relays
        };
        for step in [RelayStep::Allocated, RelayStep::Refused, RelayStep::Asking] {
            assert_eq!(verdict(&at(11, &with(step))), Verdict::Leave, "{step:?}");
        }
        let reflexive = Facts {
            reflexive: true,
            ..at(11, &blocked)
        };
        assert_eq!(verdict(&reflexive), Verdict::Leave);
        let works = Facts {
            a_pair_works: true,
            ..at(11, &blocked)
        };
        assert_eq!(verdict(&works), Verdict::Leave);
        assert_eq!(verdict(&at(11, &[])), Verdict::Leave);
    }

    /// A road this host never asked on is one nobody knows about: a name that
    /// did not resolve, no route at the gather's one start. On a network that
    /// drops UDP for good, that road may be the one that works.
    #[test]
    fn a_road_nobody_asked_on_is_no_proof() {
        use RelayStep as S;
        for relays in [
            tries(&[(ProtoType::Udp, S::NotAsked), (ProtoType::Tcp, S::NotAsked)]),
            tries(&[
                (ProtoType::Udp, S::NotAsked),
                (ProtoType::Tcp, S::Unreachable),
            ]),
            tries(&[(ProtoType::Udp, S::NoAnswer), (ProtoType::Tcp, S::NotAsked)]),
        ] {
            for secs in [8, 11] {
                assert_eq!(verdict(&at(secs, &relays)), Verdict::Leave, "{relays:?}");
            }
        }
    }

    /// A TCP connection still in the making at the bound may be a name still
    /// looked up: a resolver that answers nothing blocks no relay.
    #[test]
    fn a_name_still_looked_up_is_no_proof() {
        let relays = tries(&[
            (ProtoType::Udp, RelayStep::Connecting),
            (ProtoType::Tcp, RelayStep::Connecting),
        ]);
        assert_eq!(verdict(&at(8, &relays)), Verdict::Wait);
        assert_eq!(verdict(&at(11, &relays)), Verdict::Leave);
    }

    /// A URL of a kind this build never asks says nothing either way.
    #[test]
    fn a_url_this_build_has_no_road_for_is_left_out() {
        let mut relays = blocked();
        relays.push(RelayTry {
            proto: ProtoType::Tcp,
            step: RelayStep::Unsupported,
        });
        assert_eq!(verdict(&at(11, &relays)), Verdict::NoPath);
        assert_eq!(verdict(&at(11, &relays[4..])), Verdict::Leave);
    }

    #[test]
    fn the_word_names_the_policy_only_where_the_policy_shuts_the_mesh() {
        let overlay = |allow, auto| RcOverlay {
            allow,
            auto,
            ..Default::default()
        };
        assert_eq!(word(&overlay(false, false)), "no_path_mesh_off");
        assert_eq!(word(&overlay(false, true)), "no_path_mesh_off");
        assert_eq!(word(&overlay(true, false)), "no_path");
        assert_eq!(word(&overlay(true, true)), "no_path");
    }

    #[test]
    fn the_log_names_each_relays_end() {
        assert_eq!(
            Ends(&blocked()).to_string(),
            "udp no answer, udp no answer, tcp no connection yet, tcp closed by the far end"
        );
    }
}
