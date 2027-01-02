// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! One pass over a network: its reading, and the message each device gets from
//! it. The only place that makes a list or a delta of the network's devices
//! (`every_message_about_other_devices_is_made_here`).

use std::collections::{HashMap, HashSet};

use bson::{DateTime, oid::ObjectId};
use roomler_ai_remote_control::{
    models::{AgentStatus, BlockList, NodeRef, OverlayNode},
    signaling::{NetmapPeer, OverlayNetworkInfo, RelayStrategyWire, ServerMsg},
};
use roomler_ai_services::dao::network_reads::Unread;

use super::{Behind, Job, Net, News, Told, Work};
use crate::{
    NetworkState, derp_acl,
    network_view::NetworkView,
    overlay::{
        Delivery, push_to_node, repush_forced_pairs_on_join, server_relay_verdict,
        stun_urls_from_turn,
    },
};

/// How many devices' rows one delta carries at most; more go out as several.
///
/// The tightest bound on the way is the device's own: every released daemon
/// takes a WebSocket frame of 16 MiB (tungstenite's default, which it never
/// changed) and ends the connection above it. A row has about 520 bytes, so
/// this is half a megabyte, and each of the rows may have 16 KiB before the
/// frame comes to the bound.
const ROWS_A_DELTA: usize = 1_000;

/// Which device a node is, among agents and tunnel clients.
fn device(node_ref: &NodeRef) -> ObjectId {
    match node_ref {
        NodeRef::Agent { agent_id } => *agent_id,
        NodeRef::TunnelClient { tunnel_client_id } => *tunnel_client_id,
    }
}

/// Whether the device has its socket on this pod.
fn is_here(state: &NetworkState, node_ref: &NodeRef) -> bool {
    match node_ref {
        NodeRef::Agent { agent_id } => state.fleet.rc_hub.is_agent_online(*agent_id),
        NodeRef::TunnelClient { tunnel_client_id } => {
            state.overlay_nodes_by_id.contains_key(tunnel_client_id)
        }
    }
}

/// Monotonic-enough: a wall-clock millisecond. The devices do not compare it;
/// the order is the socket's.
fn epoch() -> u64 {
    DateTime::now().timestamp_millis().max(0) as u64
}

/// The news of a pass beside its reading.
struct Change<'a> {
    view: &'a NetworkView,
    news: &'a News,
    /// The nodes that changed and are in the network.
    changed: Vec<&'a OverlayNode>,
    /// Who has left: handed in as such, or handed in as changed and not in the
    /// reading, or in the last one and not in this. So whatever a pod missed is
    /// said with its next reading, for whichever reason that comes.
    gone: HashMap<ObjectId, Option<NodeRef>>,
    /// The nodes whose device has its socket on this pod.
    connected: HashSet<ObjectId>,
    /// The access rules that cannot be read are others than at the last reading,
    /// so what any device may see can have changed. Nobody hands that in: such a
    /// row comes with another version of the server or is repaired by hand.
    rules_turned: bool,
}

impl<'a> Change<'a> {
    fn of(view: &'a NetworkView, job: &'a Job, connected: HashSet<ObjectId>) -> Self {
        let news = &job.news;
        let here: HashMap<ObjectId, &OverlayNode> = view
            .nodes()
            .iter()
            .filter_map(|node| Some((node.id?, node)))
            .collect();
        let mut gone: HashMap<ObjectId, Option<NodeRef>> = HashMap::new();
        let handed_in = news.gone.iter().map(|(id, gone)| (id, &gone.node_ref));
        for (id, node_ref) in handed_in.filter(|(id, _)| !here.contains_key(id)) {
            gone.insert(*id, node_ref.clone());
        }
        for id in news.changed.iter().filter(|id| !here.contains_key(id)) {
            gone.entry(*id).or_default();
        }
        for (id, node_ref) in job.devices.iter().filter(|(id, _)| !here.contains_key(id)) {
            gone.entry(*id)
                .or_default()
                .get_or_insert_with(|| node_ref.clone());
        }
        let changed = news.changed.iter().filter_map(|id| here.get(id).copied());
        let odd_rules: HashSet<_> = view.odd_rules().iter().map(|rule| rule.row).collect();
        Self {
            view,
            news,
            changed: changed.collect(),
            gone,
            connected,
            rules_turned: odd_rules != job.odd_rules,
        }
    }

    /// Whether `node` is there now. One that has its socket on this pod is, and
    /// so is one that has just said something, whatever its last heartbeat says,
    /// unless it has left since.
    ///
    /// The heartbeat is a write. While the database takes none, those of every
    /// device grow old together, and one that is fresh again is no news: who was
    /// told meanwhile that a connected device is away would go on not dialing it.
    /// A socket that brings nothing is ended before a heartbeat counts as old.
    fn is_there(&self, node: &OverlayNode) -> bool {
        let heard = |id| self.connected.contains(&id) || self.news.spoke.contains(&id);
        if node.id.is_some_and(heard) {
            matches!(node.status, AgentStatus::Online)
        } else {
            self.view.is_there(node)
        }
    }

    /// `about`'s row as `to` gets it, with the relay verdict of their pair, or
    /// `None` when `to` may not see it.
    ///
    /// #5321: the verdict is the pair's at the push, not at the reading: a pin
    /// can come or end between them. So a row is made right before its message
    /// goes out, with nothing awaited in between.
    fn row(
        &self,
        to: &OverlayNode,
        about: &OverlayNode,
        verdict: &impl Fn(&OverlayNode, &OverlayNode) -> Option<RelayStrategyWire>,
    ) -> Option<NetmapPeer> {
        let mut row = self.view.row(to, about, self.is_there(about))?;
        row.relay_strategy = verdict(to, about);
        Some(row)
    }

    /// The other nodes of the network.
    fn others(&self, of: &OverlayNode) -> impl Iterator<Item = &'a OverlayNode> + use<'a> {
        let id = of.id;
        self.view.nodes().iter().filter(move |node| node.id != id)
    }

    /// Everything `to` may see: the full list's rows.
    fn all_for(
        &self,
        to: &OverlayNode,
        verdict: &impl Fn(&OverlayNode, &OverlayNode) -> Option<RelayStrategyWire>,
    ) -> Vec<NetmapPeer> {
        self.others(to)
            .filter_map(|about| self.row(to, about, verdict))
            .collect()
    }

    /// The rows `to` gets of what changed, and the nodes it has to drop.
    ///
    /// A device drops a peer only when it is told to: leaving the peer out of a
    /// message, or saying that it is not reachable, changes nothing about one
    /// that is installed. So a node that `to` may not see is named, not skipped.
    fn delta_for(
        &self,
        to: &OverlayNode,
        behind: Option<&Behind>,
        verdict: &impl Fn(&OverlayNode, &OverlayNode) -> Option<RelayStrategyWire>,
    ) -> (Vec<NetmapPeer>, Vec<ObjectId>) {
        let id = to.id.unwrap_or_default();
        let missed = behind.iter().flat_map(|b| &b.gone);
        let missed =
            missed.filter(|id| !self.gone.contains_key(id) && self.view.node(**id).is_none());
        let mut removes: Vec<ObjectId> = self.gone.keys().chain(missed).copied().collect();
        let mut upserts = Vec::new();

        let all = self.news.everything || self.rules_turned || behind.is_some();
        // D0 (overlay v3): the device changed itself. The verdict of each of its
        // edges may have changed with it, on its own side as well, and an end
        // that keeps an older verdict can wedge the pair without either end
        // noticing: with both ends told to dial, neither one allocates. So it
        // gets its peers' rows again. A device from before the verdicts has no
        // use for them.
        let its_own = to.supports_server_relay_strategy
            && self.news.changed.contains(&id)
            && self.is_there(to);
        // D2: a pair whose verdict changed. For the devices that read verdicts.
        let of_pairs: HashSet<ObjectId> = if to.supports_server_relay_strategy {
            let ends = self.news.pairs.iter();
            ends.filter_map(|[a, b]| match id {
                id if id == *a => Some(*b),
                id if id == *b => Some(*a),
                _ => None,
            })
            .collect()
        } else {
            HashSet::new()
        };
        let mut tell = |about: &OverlayNode, or_drop: bool| match self.row(to, about, verdict) {
            Some(row) => upserts.push(row),
            None if or_drop => removes.extend(about.id),
            None => {}
        };
        if all || its_own {
            for about in self.others(to) {
                let news = about.id.is_some_and(|id| self.news.changed.contains(&id));
                tell(about, all || news);
            }
        } else {
            for about in self.changed.iter().filter(|about| about.id != to.id) {
                tell(about, true);
            }
            let told = |id: &ObjectId| self.news.changed.contains(id);
            for id in of_pairs.iter().filter(|id| !told(id)) {
                if let Some(about) = self.view.node(*id) {
                    tell(about, false);
                }
            }
        }
        (upserts, removes)
    }
}

/// The list's network block. The addresses it names are the ones the reading
/// has, so a network that has grown says so with the next list.
fn info_for(state: &NetworkState, view: &NetworkView, to: &OverlayNode) -> OverlayNetworkInfo {
    let network = view.network();
    let list = view.for_lists();
    let blocks = if list.blocks.is_empty() {
        // A network from before the block registry has its own range only.
        BlockList::single(&network.cidr)
    } else {
        BlockList::new(&list.blocks)
    };
    OverlayNetworkInfo {
        // FR-47 P5d: the block that holds THIS node's address, because its TUN
        // netmask and its NAT scope are derived from it. The network's own
        // range if the address is in none of them (a row leased under a range
        // that has changed since).
        cidr: blocks
            .cidr_for_ip(&to.overlay_ip)
            .unwrap_or(&network.cidr)
            .to_string(),
        cidrs: blocks.cidrs().to_vec(),
        mtu: network.mtu,
        // Phase 2 MagicDNS: the org's suffix and upstreams, with which the node
        // brings up its split-DNS resolver. No suffix: MagicDNS is off.
        magic_domain: list.magic_domain.clone(),
        nameservers: list.nameservers.clone(),
        // W2 MagicDNS: the node's own name, for `<own-name>.<domain>`: the list
        // of its peers does not have it.
        self_name: (!to.name.is_empty()).then(|| to.name.clone()),
        // NAT-traversal Phase B: the STUN endpoints a node asks for its srflx
        // candidates, from the configured coturn workers (a `turn:host:port`
        // UDP listener answers STUN Binding too). Empty without TURN.
        stun_urls: stun_urls_from_turn(state),
        // #5321: the handler of a relay request acts on it
        // (`handle_overlay_relay_request`).
        takes_derp_unanswered: true,
    }
}

impl Work for NetworkState {
    type Reading = NetworkView;

    async fn read(&self, net: Net, lists: bool) -> Result<NetworkView, Unread> {
        NetworkView::read(self, net.tenant_id, net.network_id, lists).await
    }

    async fn tell(&self, view: NetworkView, job: &Job) -> Told {
        let connected = view.nodes().iter().filter(|n| is_here(self, &n.node_ref));
        let change = Change::of(&view, job, connected.filter_map(|n| n.id).collect());
        let verdict = |to: &OverlayNode, about: &OverlayNode| server_relay_verdict(self, to, about);
        let epoch = epoch();
        let mut told = Told {
            devices: view
                .nodes()
                .iter()
                .filter_map(|node| Some((node.id?, node.node_ref.clone())))
                .collect(),
            odd_rules: view.odd_rules().to_vec(),
            ..Told::default()
        };

        // The `/derp` relay's table first, from the same reading, and then the
        // messages. A pair that the rules open is open at the relay before its
        // ends hear of it, so neither of them tries a way that is still shut. A
        // pair that they close is closed there first too: the relay never
        // carries a pair for longer than its ends are told of each other. The
        // other order would do the one late and the other too long.
        let has_table = self.derp_acl.contains_key(&job.net.network_id);
        if job.news.rules || change.rules_turned || !change.gone.is_empty() || !has_table {
            let publish = || derp_acl::publish(self, job.net.tenant_id, job.net.network_id, &view);
            job.turn.push(publish);
        }

        // Who has left hears it too, ahead of the lists: the device may be back
        // under another node, and then its list is the newer word.
        let now: HashSet<ObjectId> = view.nodes().iter().map(|n| device(&n.node_ref)).collect();
        for (id, node_ref) in &change.gone {
            let Some(node_ref) = node_ref.as_ref().filter(|r| !now.contains(&device(r))) else {
                continue;
            };
            if is_here(self, node_ref) {
                let message = delta(epoch, Vec::new(), vec![*id]);
                job.turn
                    .push(|| push_to_node(self, node_ref, message, true));
            }
        }

        // The full lists before the deltas: who waits for one has nothing yet.
        let mut listed = HashSet::new();
        let waits = |id: &ObjectId| {
            job.news.joined.contains(id) || job.behind.get(id).is_some_and(|b| b.list)
        };
        for to in view.nodes() {
            let Some(id) = to.id.filter(|id| waits(id)) else {
                continue;
            };
            listed.insert(id);
            if !is_here(self, &to.node_ref) {
                told.not_here += 1;
                continue;
            }
            told.here += 1;
            let network = info_for(self, &view, to);
            let list = ServerMsg::OverlayNetmap {
                self_ip: to.overlay_ip.clone(),
                network,
                peers: change.all_for(to, &verdict),
                epoch,
            };
            match job
                .turn
                .push(|| push_to_node(self, &to.node_ref, list, true))
            {
                None => return told,
                Some(Delivery::Sent) => {
                    job.turn.note_listed(id);
                    told.lists += 1;
                    told.sent += 1;
                    // P7: a node that restarted while a pair of its was pinned
                    // to DERP has lost the pin with its process. This is the
                    // only way it gets it back: a single-relay dialler never
                    // asks for a relay.
                    job.turn.push(|| repush_forced_pairs_on_join(self, to));
                }
                Some(Delivery::QueueFull) => {
                    told.queue_full += 1;
                    let behind = Behind {
                        list: true,
                        gone: HashSet::new(),
                    };
                    told.behind.insert(id, behind);
                }
                Some(Delivery::NotHere) => told.not_here += 1,
            }
            tokio::task::yield_now().await;
        }

        for to in view.nodes() {
            let Some(id) = to.id.filter(|id| !listed.contains(id)) else {
                continue;
            };
            if !is_here(self, &to.node_ref) {
                told.not_here += 1;
                continue;
            }
            told.here += 1;
            let behind = job.behind.get(&id);
            let (upserts, removes) = change.delta_for(to, behind, &verdict);
            if upserts.is_empty() && removes.is_empty() {
                continue;
            }
            let missed = removes.clone();
            let mut end = Delivery::Sent;
            for message in deltas(epoch, upserts, removes) {
                match job
                    .turn
                    .push(|| push_to_node(self, &to.node_ref, message, true))
                {
                    None => return told,
                    Some(Delivery::Sent) => {}
                    Some(other) => {
                        end = other;
                        break;
                    }
                }
            }
            match end {
                Delivery::Sent => told.sent += 1,
                Delivery::NotHere => told.not_here += 1,
                Delivery::QueueFull => {
                    told.queue_full += 1;
                    let behind = Behind {
                        list: false,
                        gone: missed.into_iter().collect(),
                    };
                    told.behind.insert(id, behind);
                }
            }
            tokio::task::yield_now().await;
        }
        told
    }

    fn tell_gone(&self, job: &Job) {
        let gone = job.news.gone.iter().filter(|(_, gone)| !gone.said);
        let gone: Vec<ObjectId> = gone.map(|(id, _)| *id).collect();
        if gone.is_empty() {
            return;
        }
        let epoch = epoch();
        for node_ref in job.devices.values().filter(|r| is_here(self, r)) {
            let message = delta(epoch, Vec::new(), gone.clone());
            job.turn
                .push(|| push_to_node(self, node_ref, message, true));
        }
    }
}

fn delta(epoch: u64, upserts: Vec<NetmapPeer>, removes: Vec<ObjectId>) -> ServerMsg {
    ServerMsg::OverlayNetmapDelta {
        epoch,
        upserts,
        removes,
    }
}

/// One delta, or as many as its rows need ([`ROWS_A_DELTA`]). What a device
/// drops comes with the first.
fn deltas(
    epoch: u64,
    mut upserts: Vec<NetmapPeer>,
    removes: Vec<ObjectId>,
) -> impl Iterator<Item = ServerMsg> {
    let mut removes = Some(removes);
    std::iter::from_fn(move || {
        if removes.is_none() && upserts.is_empty() {
            return None;
        }
        let rest = upserts.split_off(upserts.len().min(ROWS_A_DELTA));
        let rows = std::mem::replace(&mut upserts, rest);
        Some(delta(epoch, rows, removes.take().unwrap_or_default()))
    })
}

#[cfg(test)]
mod tests;
