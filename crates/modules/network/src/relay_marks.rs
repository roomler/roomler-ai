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

use bson::oid::ObjectId;
use roomler_ai_remote_control::{
    models::OverlayNode,
    signaling::{NetmapPeer, RelayFor},
};

/// The marks of one message that are stored: each names an address of the same message and a
/// node other than the sender, and there are at most as many as addresses.
///
/// Whether the node is in the sender's network is asked at every read ([`LiveNodes`]) and not
/// here: an answer from now would be wrong once a peer joins or leaves.
pub fn kept(_sent: Vec<RelayFor>, _candidates: &[String], _sender: ObjectId) -> Vec<RelayFor> {
    Vec::new()
}

/// The nodes that are in a network now. A mark that names any other node counts for nothing:
/// one of another organization, one that never was, or a peer that was removed or joined again
/// as a new node, whose address would else stay hidden from everybody.
pub struct LiveNodes;

impl LiveNodes {
    /// From the network's live rows.
    pub fn of(_rows: &[OverlayNode]) -> Self {
        Self
    }

    /// The network was not read: every mark counts.
    pub fn unread() -> Self {
        Self
    }
}

/// Take out of `row`, which is `node`'s on its way to `recipient`, each relay address that is
/// for other peers only. The LAN addresses of the join stay: they are nobody's allocation.
pub fn narrow(_row: &mut NetmapPeer, _node: &OverlayNode, _recipient: ObjectId, _live: &LiveNodes) {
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
                mark("[2001:db8:0:0::7]:50002", b),
                mark("203.0.113.7:50001", c),
            ]
        );
        assert!(kept(vec![mark("203.0.113.7:50001", b)], &[], me).is_empty());
    }
}
