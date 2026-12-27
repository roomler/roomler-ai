// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5309 — whom a node allocated a relay address for.
//!
//! A node that owns the TURN end of its relay links holds one allocation a peer, and nobody
//! answers on an allocation but the peer it was made for. Its address list is flat though, so
//! a peer picked "a relay address of that node" and could reach another peer's. The node now
//! says in the same message whom each address is for ([`RelayFor`]), and a peer's row leaves
//! out what is for others only.
//!
//! - A mark can only hide one of the SENDER's own addresses. It decides nothing about another
//!   node's row, and it grants nothing.
//! - An address nobody is named for, or only nodes that are not in the network, is everybody's,
//!   as every address was before.
//! - The recipient is not told that an address was left out, nor for whom it is.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;

use bson::oid::ObjectId;
use roomler_ai_remote_control::{
    models::OverlayNode,
    signaling::{NetmapPeer, RelayFor},
};
use tracing::warn;

/// An address as it is compared: never as text, since one address has several spellings.
fn parsed(address: &str) -> Option<SocketAddr> {
    let a: SocketAddr = address.parse().ok()?;
    Some(SocketAddr::new(a.ip().to_canonical(), a.port()))
}

/// The marks of one message that are stored: each names an address of the same message and a
/// node other than the sender, and there are at most as many as addresses. An address that
/// would lose a mark to that bound loses them all and is everybody's: with only some of them
/// left it would be hidden from a peer that was named for it.
///
/// Whether the node is in the sender's network is asked at every read ([`LiveNodes`]) and not
/// here: an answer from now would be wrong once a peer joins or leaves.
pub fn kept(sent: Vec<RelayFor>, candidates: &[String], sender: ObjectId) -> Vec<RelayFor> {
    let known: HashSet<SocketAddr> = candidates.iter().filter_map(|c| parsed(c)).collect();
    let mut seen = HashSet::new();
    let marks: Vec<(SocketAddr, RelayFor)> = sent
        .into_iter()
        .filter(|m| m.node_id != sender)
        .filter_map(|m| Some((parsed(&m.endpoint)?, m)))
        .filter(|(a, m)| known.contains(a) && seen.insert((*a, m.node_id)))
        .collect();
    let beyond = marks.iter().skip(candidates.len());
    let cut: HashSet<SocketAddr> = beyond.map(|(a, _)| *a).collect();
    marks
        .into_iter()
        .take(candidates.len())
        .filter(|(a, _)| !cut.contains(a))
        .map(|(_, m)| m)
        .collect()
}

/// The nodes that are in a network now. A mark that names any other node counts for nothing:
/// one of another organization, one that never was, or a peer that was removed or joined again
/// as a new node, whose address would else stay hidden from everybody.
pub struct LiveNodes(Option<HashSet<ObjectId>>);

impl LiveNodes {
    /// From the network's live rows.
    pub fn of(rows: &[OverlayNode]) -> Self {
        Self(Some(rows.iter().filter_map(|n| n.id).collect()))
    }

    /// From a read of the live rows among those that the marks name. After one that failed,
    /// every mark counts.
    pub fn read<E: std::fmt::Display>(rows: Result<Vec<OverlayNode>, E>) -> Self {
        match rows {
            Ok(rows) => Self::of(&rows),
            Err(e) => {
                warn!(%e, "overlay: the nodes that relay marks name could not be read; every mark counts for this push");
                Self::unread()
            }
        }
    }

    /// Nobody was asked for: every mark counts.
    pub fn unread() -> Self {
        Self(None)
    }

    fn has(&self, node: &ObjectId) -> bool {
        self.0.as_ref().is_none_or(|live| live.contains(node))
    }
}

/// Take out of `row`, which is `node`'s on its way to `recipient`, each relay address that is
/// for other peers only. The LAN addresses of the join stay: they are nobody's allocation.
pub fn narrow(row: &mut NetmapPeer, node: &OverlayNode, recipient: ObjectId, live: &LiveNodes) {
    let mut is_for_it: HashMap<SocketAddr, bool> = HashMap::new();
    for mark in node.relay_for.iter().filter(|m| live.has(&m.node_id)) {
        if let Some(address) = parsed(&mark.endpoint) {
            *is_for_it.entry(address).or_default() |= mark.node_id == recipient;
        }
    }
    let shown = |e: &str| parsed(e).is_none_or(|a| is_for_it.get(&a) != Some(&false));
    row.endpoints
        .retain(|e| shown(e) || node.lan_endpoints.contains(e));
    // The standing allocation is lent to one pair at a time, and a peer that finds no address
    // of its own falls back to it.
    if row
        .warm_relay_endpoint
        .as_deref()
        .is_some_and(|w| !shown(w))
    {
        row.warm_relay_endpoint = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(endpoint: &str, node_id: ObjectId) -> RelayFor {
        RelayFor {
            endpoint: endpoint.into(),
            node_id,
        }
    }

    /// What a device sends is bounded by what it says about itself: only its own addresses,
    /// however they are written, never itself, no pair twice, no more marks than addresses.
    /// The last of these marks is one too many, and its address loses the one before it too.
    #[test]
    fn a_message_keeps_only_marks_on_its_own_addresses() {
        let (me, b, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let mine = [
            "192.168.1.5:41641".to_string(),
            "203.0.113.7:50001".to_string(),
            "[2001:db8::7]:50002".to_string(),
        ];
        let sent = vec![
            mark("198.51.100.9:50001", b),
            mark("203.0.113.7:50009", b),
            mark("not an address", b),
            mark("203.0.113.7:50001", me),
            mark("[::ffff:203.0.113.7]:50001", b),
            mark("203.0.113.7:50001", b),
            mark("[2001:db8:0:0::7]:50002", b),
            mark("203.0.113.7:50001", c),
            mark("[2001:db8::7]:50002", c),
        ];
        assert_eq!(
            kept(sent, &mine, me),
            vec![
                mark("[::ffff:203.0.113.7]:50001", b),
                mark("203.0.113.7:50001", c),
            ]
        );
        assert!(kept(vec![mark("203.0.113.7:50001", b)], &[], me).is_empty());
    }

    /// One address for more peers than the message has addresses: it is everybody's then. Were
    /// some of its marks kept, it would be hidden from the peers whose marks were not. The
    /// other address keeps its own.
    #[test]
    fn an_address_with_too_many_marks_is_everybodys() {
        let (me, peers) = (ObjectId::new(), [(); 3].map(|_| ObjectId::new()));
        let mine = ["203.0.113.7:50001", "203.0.113.7:50002"].map(String::from);
        let mut sent = vec![mark(&mine[1], peers[0])];
        sent.extend(peers.iter().map(|p| mark(&mine[0], *p)));
        assert_eq!(kept(sent, &mine, me), vec![mark(&mine[1], peers[0])]);
    }
}
