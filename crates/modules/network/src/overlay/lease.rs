// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5580 — a device's first place in a network: an address and a name that no other
//! live node has.
//!
//! The unique indexes of `overlay_nodes` decide who has what, and the one that refused
//! a write says what the next try needs anew. Several devices of one machine name that
//! join at the same moment are told the same free name; one of them gets it, and each of
//! the others takes a name that holds its own ordinal in the network.
//!
//! An address that was allocated is kept for the next try. Only one that another node
//! turned out to have is left behind, as is the one of a join that ends without a node.
//! Neither goes back to the pool: a write whose answer was lost may have gone through,
//! and an address in the pool that a live node has costs the next joiner a try.

use roomler_ai_remote_control::models::OverlayNetwork;
use roomler_ai_services::dao::overlay_node::Taken;

use super::*;

/// How many names [`name_of_its_own`] has for one device.
pub(super) const NAMES_OF_ITS_OWN: u32 = 3;
/// Writes a first join makes at most: with the free name, with each of its own, and two
/// more for addresses that turn out to be taken.
const TRIES: u32 = 1 + NAMES_OF_ITS_OWN + 2;

/// Why a join has no fresh node.
pub(super) enum NotTaken {
    /// The device has a live node by now: another join of its own wrote it.
    HasNode,
    /// What the device is told.
    Refused(OverlayJoinRefusal, String),
}

/// Write the node that `node` makes of a name and an address, both this device's own.
pub(super) async fn take(
    state: &NetworkState,
    network: &OverlayNetwork,
    network_id: ObjectId,
    base_name: &str,
    node: impl Fn(String, String) -> NewOverlayNode,
) -> Result<OverlayNode, NotTaken> {
    let tenant_id = network.tenant_id;
    let mut name = unique_node_name(state, tenant_id, network_id, base_name, None).await;
    let mut names_lost = 0;
    let mut kept: Option<(u32, String)> = None;
    for attempt in 1..=TRIES {
        let (ordinal, ip) = match kept.take() {
            Some(address) => address,
            None => allocate(state, network, network_id).await?,
        };
        if names_lost > 0 {
            name = name_of_its_own(base_name, names_lost, Some(ordinal));
        }
        let written = state.overlay_nodes.create(node(name.clone(), ip.clone()));
        let refusal = match written.await {
            Ok(n) => return Ok(n),
            Err(DaoError::DuplicateKey(refusal)) => refusal,
            Err(e) => {
                warn!(%tenant_id, %e, "overlay.join: node create failed");
                return Err(unwritten("this device's node could not be written"));
            }
        };
        match Taken::read(&refusal) {
            Some(Taken::Machine) => return Err(NotTaken::HasNode),
            Some(Taken::Name) => {
                debug!(%tenant_id, %name, attempt,
                    "overlay.join: another node took the name in between; taking another one");
                names_lost += 1;
                kept = Some((ordinal, ip));
            }
            // A poisoned free pool: the entry is off it by now, and the next
            // allocation gets a clean one.
            Some(Taken::Address) => {
                warn!(%tenant_id, overlay_ip = %ip, attempt, %refusal,
                    "overlay.join: allocated address is already taken; re-allocating");
            }
            None => {
                warn!(%tenant_id, overlay_ip = %ip, %name, attempt, %refusal,
                    "overlay.join: the name or the address is taken; taking both anew");
                names_lost += 1;
            }
        }
    }
    warn!(%tenant_id, tries = TRIES, "overlay.join: no address of its own was found");
    Err(unwritten("no free address was found for this device"))
}

fn unwritten(what: &str) -> NotTaken {
    NotTaken::Refused(OverlayJoinRefusal::StoreUnavailable, what.to_string())
}

/// The name for a device whose name went to another node `lost` times (from 1): `base`
/// and its ordinal in the network, which no other live node has.
///
/// Somebody can have that name all the same, since the free number that
/// [`unique_node_name`] finds can be this one; hence the `n`. And a device can be called
/// just so by a person; hence, at last, the time. Without an ordinal (an address outside
/// the network's blocks) it is the time alone.
pub(super) fn name_of_its_own(base: &str, lost: u32, ordinal: Option<u32>) -> String {
    match (ordinal, lost) {
        (Some(o), 0 | 1) => suffixed(base, o),
        (Some(o), 2) => suffixed(base, format_args!("n{o}")),
        (Some(o), _) => suffixed(base, format_args!("{o}-{}", next_epoch())),
        (None, _) => suffixed(base, next_epoch()),
    }
}

/// An ordinal of the network that no other joiner has, and its address.
async fn allocate(
    state: &NetworkState,
    network: &OverlayNetwork,
    network_id: ObjectId,
) -> Result<(u32, String), NotTaken> {
    let networks = &state.overlay_networks;
    // Multi-org P2a: the allocation is bounded by the network's
    // OWN block ceiling — exhaustion refuses the join loudly
    // instead of leasing into a neighbor tenant's block.
    //
    // FR-47 P5c: with multi-block on, a full space GROWS instead
    // of refusing — a block is appended at the tail, which adds
    // ordinals above everything already leased and moves no
    // existing device. Off (the default), this is exactly the
    // P2a call it replaces.
    let host = if state.settings.overlay.multi_block_enabled {
        networks
            .allocate_host_or_grow(network, state.settings.overlay.block_prefix)
            .await
    } else {
        let blocks = networks.block_list(network).await;
        networks.allocate_host(network_id, blocks.capacity()).await
    };
    let host = host.map_err(|e| match e {
        // Exhaustion vs a store fault are different problems with different fixes: one
        // needs a bigger block, the other needs a retry. `allocate_host` reports
        // exhaustion as `Validation`, in words of its own.
        DaoError::Validation(_) => {
            NotTaken::Refused(OverlayJoinRefusal::AddressSpaceExhausted, format!("{e}"))
        }
        e => {
            warn!(tenant_id = %network.tenant_id, %e, "overlay.join: no address could be allocated");
            unwritten("no address could be allocated")
        }
    })?;
    // FR-47 P5c — resolve through the BLOCK LIST, not the
    // network's single cidr: past the first block, ordinal N does
    // not live in `network.cidr` at all. A single-block list is
    // byte-for-byte `overlay_ip`, so this is unchanged for every
    // network that has not grown.
    //
    // Read after the allocation: a list from before would not know
    // about a block this very call appended.
    let blocks = networks.block_list(network).await;
    match blocks.ip_for_ordinal(host) {
        Some(ip) => Ok((host, ip)),
        None => Err(NotTaken::Refused(
            OverlayJoinRefusal::NetworkUnavailable,
            format!(
                "the network's address space {:?} cannot express host ordinal {host}",
                blocks.cidrs()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each name a device asks for is another one, holds its ordinal, and is one DNS
    /// label however long the machine's name is.
    #[test]
    fn a_device_that_loses_its_name_takes_one_with_its_own_ordinal() {
        assert_eq!(name_of_its_own("pc", 1, Some(37)), "pc-37");
        assert_eq!(name_of_its_own("pc", 2, Some(37)), "pc-n37");
        assert!(name_of_its_own("pc", 3, Some(37)).starts_with("pc-37-"));
        assert!(name_of_its_own("pc", 1, None).starts_with("pc-"));
        let long = "a".repeat(63);
        for lost in 1..=NAMES_OF_ITS_OWN {
            let name = name_of_its_own(&long, lost, Some(4_194_302));
            assert!(name.len() <= 63, "{name}");
            assert_eq!(dns_label(&name, ""), name, "one DNS label");
            assert!(name.contains("4194302"), "{name}");
        }
    }

    /// The base gives way to the number, and leaves no dash of its own behind.
    #[test]
    fn a_long_name_makes_room_for_its_number() {
        assert_eq!(suffixed("pc", 2), "pc-2");
        assert_eq!(
            suffixed(&"a".repeat(61), 2),
            format!("{}-2", "a".repeat(61))
        );
        assert_eq!(
            suffixed(&"a".repeat(62), 2),
            format!("{}-2", "a".repeat(61))
        );
        let dash = format!("{}-{}", "a".repeat(60), "bb");
        assert_eq!(suffixed(&dash, 2), format!("{}-2", "a".repeat(60)));
    }
}
