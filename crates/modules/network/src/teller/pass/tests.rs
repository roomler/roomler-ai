// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What each device gets from a reading made by hand.

use super::*;
use crate::teller::{Gone, pair_of};
use bson::doc;
use roomler_ai_remote_control::models::{
    OverlayAclMode, OverlayNetwork, OverlayPolicy, OverlayRule, OverlaySelector, OverlayTarget,
    PortRange, ProtocolKind,
};
use roomler_ai_services::dao::base::OddRow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Nodes 1, 2, 3 and so on of one network, all there, all reading verdicts.
struct Mesh {
    network: OverlayNetwork,
    nodes: Vec<OverlayNode>,
    policies: Vec<OverlayPolicy>,
    owners: HashMap<ObjectId, ObjectId>,
    /// Which agents were heard lately; `None`: all of them.
    heard: Option<HashMap<ObjectId, bool>>,
}

fn id(n: usize) -> ObjectId {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&(n as u64).to_be_bytes());
    ObjectId::from_bytes(bytes)
}

fn mesh(of: usize) -> Mesh {
    let now = DateTime::now();
    let (tenant, network) = (ObjectId::new(), ObjectId::new());
    let network = OverlayNetwork {
        id: Some(network),
        tenant_id: tenant,
        ..bson::from_document(doc! {
            "tenant_id": tenant, "cidr": "192.0.2.0/24", "mtu": 1280,
            "next_host": 1, "created_at": now, "updated_at": now,
        })
        .expect("a network")
    };
    let node = |n: usize| {
        let device = bson::to_bson(&NodeRef::Agent {
            agent_id: ObjectId::new(),
        })
        .unwrap();
        bson::from_document(doc! {
            "_id": id(n), "tenant_id": tenant, "network_id": network.id,
            "node_ref": device, "machine_id": format!("machine-{n}"), "name": format!("node-{n}"),
            "overlay_ip": format!("192.0.2.{}", n % 250), "wg_public_key": format!("key-{n}"),
            "supports_server_relay_strategy": true,
            "status": bson::to_bson(&AgentStatus::Online).unwrap(),
            "last_seen_at": now, "created_at": now, "updated_at": now,
        })
        .expect("a node")
    };
    let nodes = (1..=of).map(node).collect();
    Mesh {
        network,
        nodes,
        policies: Vec::new(),
        owners: HashMap::new(),
        heard: None,
    }
}

impl Mesh {
    /// The rules bind now, and there is one: the devices of one person, which
    /// are `theirs`, see everybody. Nobody else sees anybody.
    fn enforces(mut self, theirs: &[usize]) -> Self {
        let person = ObjectId::new();
        let now = DateTime::now();
        self.network.acl_mode = OverlayAclMode::Enforce;
        self.owners = theirs.iter().map(|n| (id(*n), person)).collect();
        self.policies = vec![OverlayPolicy {
            id: None,
            tenant_id: self.network.tenant_id,
            name: "theirs".into(),
            enabled: true,
            sources: vec![OverlaySelector::UserId { user_id: person }],
            via: vec![OverlayTarget::AllNodes],
            destinations: vec![OverlayRule {
                cidr: "0.0.0.0/0".into(),
                port_range: PortRange {
                    low: 1,
                    high: u16::MAX,
                },
                proto: ProtocolKind::Any,
            }],
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }];
        self
    }

    fn view(&self) -> NetworkView {
        NetworkView::made(
            self.network.clone(),
            self.nodes.clone(),
            self.policies.clone(),
            &self.owners,
            self.heard.as_ref(),
        )
    }

    fn at(&mut self, n: usize) -> &mut OverlayNode {
        self.nodes
            .iter_mut()
            .find(|node| node.id == Some(id(n)))
            .unwrap()
    }
}

fn ids(ns: &[usize]) -> HashSet<ObjectId> {
    ns.iter().map(|n| id(*n)).collect()
}

fn job(news: News, last: &[usize]) -> Job {
    let device = |n: &usize| {
        let agent_id = ObjectId::new();
        (id(*n), NodeRef::Agent { agent_id })
    };
    Job {
        net: Net {
            tenant_id: ObjectId::new(),
            network_id: ObjectId::new(),
        },
        news,
        behind: HashMap::new(),
        devices: Arc::new(last.iter().map(device).collect()),
        odd_rules: HashSet::new(),
        failing: false,
        turn: Default::default(),
    }
}

/// What `to` gets, as node numbers: the rows and the drops, in order.
fn gets(view: &NetworkView, job: &Job, to: usize) -> (Vec<usize>, Vec<usize>) {
    let change = Change::of(view, job, HashSet::new());
    let to = view.node(id(to)).expect("the receiver");
    let behind = job.behind.get(&to.id.unwrap());
    let (rows, drops) = change.delta_for(to, behind, &|_, _| None);
    let number = |id: &ObjectId| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&id.bytes()[4..]);
        u64::from_be_bytes(bytes) as usize
    };
    let mut rows: Vec<usize> = rows.iter().map(|row| number(&row.node_id)).collect();
    let mut drops: Vec<usize> = drops.iter().map(number).collect();
    rows.sort();
    drops.sort();
    (rows, drops)
}

/// A change goes to the others as a row; the device that changed gets its
/// peers' rows again, for the verdicts of its own side, if it reads them.
#[test]
fn a_change_goes_to_everybody_else() {
    let mut mesh = mesh(4);
    let news = News {
        changed: ids(&[2]),
        ..News::default()
    };
    let job = job(news, &[1, 2, 3, 4]);
    let view = mesh.view();
    assert_eq!(gets(&view, &job, 1), (vec![2], vec![]));
    assert_eq!(gets(&view, &job, 2), (vec![1, 3, 4], vec![]));
    mesh.at(2).supports_server_relay_strategy = false;
    assert_eq!(gets(&mesh.view(), &job, 2), (vec![], vec![]));
}

/// Two changes in one pass: one message each, with what the other one is now.
#[test]
fn changes_of_one_pass_go_out_together() {
    let mesh = mesh(4);
    let news = News {
        changed: ids(&[2, 3]),
        ..News::default()
    };
    let job = job(news, &[]);
    let view = mesh.view();
    assert_eq!(gets(&view, &job, 1), (vec![2, 3], vec![]));
    assert_eq!(gets(&view, &job, 2), (vec![1, 3, 4], vec![]));
}

/// A node that is handed in as gone, one that was handed in as changed and is
/// in the network no more, and one that the last reading had and this one has
/// not: each device drops them.
#[test]
fn a_node_that_is_not_in_the_reading_is_dropped_whoever_said_so() {
    let mesh = mesh(3);
    let news = News {
        changed: ids(&[7]),
        gone: HashMap::from([(id(8), Gone::default())]),
        ..News::default()
    };
    let job = job(news, &[1, 2, 3, 9]);
    assert_eq!(gets(&mesh.view(), &job, 1), (vec![], vec![7, 8, 9]));
}

/// The rules shape each message for its receiver: who may not see the node that
/// changed is told to drop it.
#[test]
fn each_device_gets_what_it_may_see() {
    let mesh = mesh(4).enforces(&[1, 2]);
    let news = News {
        changed: ids(&[2, 3]),
        ..News::default()
    };
    let job = job(news, &[]);
    let view = mesh.view();
    assert_eq!(gets(&view, &job, 1), (vec![2, 3], vec![]));
    // Its own change brings it its peers; the one it may not see is not named
    // unless there is news of it.
    assert_eq!(gets(&view, &job, 2), (vec![1, 3, 4], vec![]));
    assert_eq!(gets(&view, &job, 3), (vec![], vec![2]));
    assert_eq!(gets(&view, &job, 4), (vec![], vec![2, 3]));
}

/// When everything is news, each device gets every row it may see and drops
/// every other node.
#[test]
fn everything_names_every_node() {
    let mut mesh = mesh(3).enforces(&[1]);
    mesh.at(1).supports_server_relay_strategy = false;
    let news = News {
        everything: true,
        ..News::default()
    };
    let job = job(news, &[]);
    let view = mesh.view();
    assert_eq!(gets(&view, &job, 1), (vec![2, 3], vec![]));
    assert_eq!(gets(&view, &job, 2), (vec![], vec![1, 3]));
}

/// When another access rule cannot be read than at the last reading, or one can
/// again, each device gets all it may see now and drops the rest: nobody hands
/// that in. While the same one cannot be read, a change is told as ever.
#[test]
fn a_rule_that_cannot_be_read_any_more_or_again_concerns_everybody() {
    let mesh = mesh(3).enforces(&[1]);
    let view = |odd: &[usize]| {
        let row = |n: &usize| OddRow {
            row: Some(id(*n)),
            why: "as the test has it".into(),
        };
        mesh.view().with_odd_rules(odd.iter().map(row).collect())
    };
    let job = |odd: &[usize]| Job {
        odd_rules: odd.iter().map(|n| Some(id(*n))).collect(),
        ..job(News::default(), &[])
    };
    let cases: [(&[usize], &[usize]); 3] = [(&[50], &[]), (&[], &[50]), (&[51], &[50])];
    for (now, before) in cases {
        let (view, job) = (view(now), job(before));
        assert_eq!(gets(&view, &job, 1), (vec![2, 3], vec![]), "{now:?}");
        assert_eq!(gets(&view, &job, 2), (vec![], vec![1, 3]), "{now:?}");
    }
    let (view, job) = (view(&[50]), job(&[50]));
    assert_eq!(gets(&view, &job, 1), (vec![], vec![]));
    assert_eq!(gets(&view, &job, 2), (vec![], vec![]));
}

/// A device that is behind gets everything, and drops what it was not told of.
#[test]
fn who_is_behind_gets_everything() {
    let mesh = mesh(3);
    let mut job = job(News::default(), &[]);
    let missed = Behind {
        list: false,
        gone: ids(&[8]),
    };
    job.behind.insert(id(1), missed);
    let view = mesh.view();
    assert_eq!(gets(&view, &job, 1), (vec![2, 3], vec![8]));
    assert_eq!(gets(&view, &job, 2), (vec![], vec![]));
}

/// A pair's new verdict goes to its two ends, the ones that read verdicts, and
/// a rule that keeps an end from the other is not said again with it.
#[test]
fn a_pair_s_verdict_goes_to_its_ends() {
    let news = || News {
        pairs: [pair_of(id(3), id(1))].into(),
        ..News::default()
    };
    let mut mesh = mesh(3);
    let view = mesh.view();
    assert_eq!(gets(&view, &job(news(), &[]), 1), (vec![3], vec![]));
    assert_eq!(gets(&view, &job(news(), &[]), 3), (vec![1], vec![]));
    assert_eq!(gets(&view, &job(news(), &[]), 2), (vec![], vec![]));
    mesh.at(1).supports_server_relay_strategy = false;
    assert_eq!(gets(&mesh.view(), &job(news(), &[]), 1), (vec![], vec![]));
    let mesh = mesh.enforces(&[1]);
    assert_eq!(gets(&mesh.view(), &job(news(), &[]), 3), (vec![], vec![]));
}

/// Who has just said something is there, whatever its last heartbeat says, and
/// so is who has its socket here, unless its row says that it has left since.
/// The same in a list and in a delta.
#[test]
fn a_device_that_spoke_or_is_connected_is_there_until_it_leaves() {
    let mut mesh = mesh(3);
    let there = |mesh: &Mesh, news: News, connected: &[usize]| {
        let (view, job) = (mesh.view(), job(news, &[]));
        let change = Change::of(&view, &job, ids(connected));
        let to = view.node(id(1)).unwrap();
        let (delta, _) = change.delta_for(to, None, &|_, _| None);
        let list = change.all_for(to, &|_, _| None);
        let in_list = list.iter().find(|row| row.node_id == id(2)).unwrap();
        assert_eq!(delta[0].reachable, in_list.reachable);
        delta[0].reachable
    };
    let news = |spoke: &[usize]| News {
        changed: ids(&[2]),
        spoke: ids(spoke),
        ..News::default()
    };
    assert!(there(&mesh, news(&[]), &[]));
    assert!(there(&mesh, news(&[2]), &[2]));
    // Back after a long time: its row says so, its heartbeat does not yet. Or
    // its heartbeats could not be written.
    mesh.heard = Some(HashMap::new());
    assert!(!there(&mesh, news(&[]), &[1, 3]));
    assert!(there(&mesh, news(&[2]), &[]));
    assert!(there(&mesh, news(&[]), &[2]));
    mesh.at(2).status = AgentStatus::Offline;
    assert!(!there(&mesh, news(&[]), &[]));
    assert!(!there(&mesh, news(&[2]), &[]));
    assert!(!there(&mesh, news(&[]), &[2]));
}

/// #5321: each row of a list and of a delta has the verdict of its own pair,
/// asked for in the direction it goes, and none is asked for a row that does
/// not go out.
#[test]
fn every_row_has_the_verdict_of_its_pair() {
    let mesh = mesh(3).enforces(&[1]);
    let view = mesh.view();
    let news = News {
        changed: ids(&[2, 3]),
        ..News::default()
    };
    let job = job(news, &[]);
    let change = Change::of(&view, &job, HashSet::new());
    let asked = RefCell::new(Vec::new());
    let verdict = |to: &OverlayNode, about: &OverlayNode| {
        asked.borrow_mut().push((to.id.unwrap(), about.id.unwrap()));
        Some(if about.id == Some(id(2)) {
            RelayStrategyWire::Derp
        } else {
            RelayStrategyWire::SingleRelayAnchor
        })
    };
    let wants = |rows: &[NetmapPeer]| {
        assert_eq!(rows.len(), 2);
        for row in rows {
            let wants = if row.node_id == id(2) {
                RelayStrategyWire::Derp
            } else {
                RelayStrategyWire::SingleRelayAnchor
            };
            assert_eq!(row.relay_strategy, Some(wants));
        }
    };
    let one = view.node(id(1)).unwrap();
    wants(&change.delta_for(one, None, &verdict).0);
    wants(&change.all_for(one, &verdict));
    change.delta_for(view.node(id(2)).unwrap(), None, &verdict);
    let mut asked = asked.into_inner();
    asked.sort();
    asked.dedup();
    assert_eq!(asked, [(id(1), id(2)), (id(1), id(3))]);
}

/// More rows than one delta carries go out as several; what a device drops
/// comes with the first. A thousand rows are far from the largest frame that a
/// device takes, with four addresses each.
#[test]
fn many_rows_go_out_as_several_deltas() {
    let full = 1_000;
    let mut mesh = mesh(2 * full + 2);
    for node in &mut mesh.nodes {
        node.endpoints = vec!["[2001:db8::ffff:ffff:ffff:ffff]:65535".into(); 4];
    }
    let view = mesh.view();
    let everything = News {
        everything: true,
        ..News::default()
    };
    let job = job(everything, &[]);
    let change = Change::of(&view, &job, HashSet::new());
    let one = view.node(id(1)).unwrap();
    let (rows, _) = change.delta_for(one, None, &|_, _| None);
    let sizes = |rows: Vec<NetmapPeer>, drops: Vec<ObjectId>| -> Vec<(usize, usize)> {
        deltas(1, rows, drops)
            .map(|message| {
                assert!(serde_json::to_vec(&message).unwrap().len() < 2 << 20);
                let ServerMsg::OverlayNetmapDelta {
                    upserts, removes, ..
                } = message
                else {
                    unreachable!()
                };
                (upserts.len(), removes.len())
            })
            .collect()
    };
    assert_eq!(
        sizes(rows.clone(), vec![id(7)]),
        [(full, 1), (full, 0), (1, 0)]
    );
    assert_eq!(sizes(rows[..full].to_vec(), vec![]), [(full, 0)]);
    assert_eq!(sizes(vec![], vec![id(7)]), [(0, 1)]);
}

/// The order holds only for messages that are made here, so no other file of the
/// server makes one. `remote_control` has the two types and is not looked at,
/// nor are tests.
#[test]
fn every_message_about_other_devices_is_made_here() {
    fn look(at: &Path, found: &mut Vec<PathBuf>, files: &mut usize) {
        for entry in std::fs::read_dir(at).expect("a source folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                look(&path, found, files);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
                *files += 1;
                let text = std::fs::read_to_string(&path).expect("a source file");
                let makes = |name: &str| text.contains(&format!("{name} {{"));
                if makes("OverlayNetmap") || makes("OverlayNetmapDelta") {
                    found.push(path);
                }
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (mut found, mut files) = (Vec::new(), 0);
    for part in ["api", "core", "db", "modules", "services"] {
        look(&crates.join(part), &mut found, &mut files);
    }
    assert!(files > 100, "looked at {files} files only");
    let found: Vec<_> = found.iter().map(|path| path.file_name().unwrap()).collect();
    assert_eq!(found, ["pass.rs"]);
}
