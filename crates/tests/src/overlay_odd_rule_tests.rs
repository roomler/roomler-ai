// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5564 — an access rule that is not in a form this server knows (a newer server may have
//! written it). A rule only ever grants, so this one grants nothing, and everything else in the
//! network goes on: the other rules, the joins, the messages. Whether the rules bind is the
//! network's own setting, so an org whose only rule is such a one has rules that allow nothing,
//! and is never one without rules.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{seed::SeededTenant, test_app::TestApp};
use crate::overlay_reading_tests::{Ws, brings, enforces, join, says_an_address};
use crate::relay_allowance_tests::{live_node, recv_t, relay_request};
use crate::session_media_plan_tests::Logged;
use bson::{Document, doc, oid::ObjectId};
use roomler_ai_mod_network::{network_view::NetworkView, overlay::load_acl};
use roomler_ai_remote_control::models::OverlayAclMode;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

const SKIPPED: &str = "overlay_rule_skipped";
const SKIP_ENDED: &str = "overlay_rule_skip_ended";

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).expect("an id")
}

/// What messages about other devices add up to for the device that got them.
#[derive(Debug, Default, PartialEq)]
struct Heard {
    sees: BTreeSet<ObjectId>,
    drops: BTreeSet<ObjectId>,
}

impl Heard {
    fn of(sees: &[ObjectId], drops: &[ObjectId]) -> Self {
        Self {
            sees: sees.iter().copied().collect(),
            drops: drops.iter().copied().collect(),
        }
    }
}

fn rows(message: &Value) -> impl Iterator<Item = &Value> {
    let lists = ["peers", "upserts"].into_iter();
    lists.flat_map(move |list| message[list].as_array().into_iter().flatten())
}

fn heard(messages: &[Value]) -> Heard {
    let mut heard = Heard::default();
    for message in messages {
        for row in rows(message) {
            let id = oid(row["node_id"].as_str().expect("a node's id"));
            heard.drops.remove(&id);
            heard.sees.insert(id);
        }
        for id in message["removes"].as_array().into_iter().flatten() {
            let id = oid(id.as_str().expect("a node's id"));
            heard.sees.remove(&id);
            heard.drops.insert(id);
        }
    }
    heard
}

/// The last row about `node` in `messages`.
fn row_of(messages: &[Value], node: ObjectId) -> &Value {
    let all = messages.iter().flat_map(rows);
    let of_it = all.filter(|row| row["node_id"] == node.to_hex());
    of_it.last().expect("a row about the node")
}

struct Device {
    ws: Ws,
    node: ObjectId,
}

impl Device {
    async fn hears(&mut self) -> Vec<Value> {
        brings(&mut self.ws).await
    }
}

struct Org {
    app: TestApp,
    seeded: SeededTenant,
    id: ObjectId,
    tag: &'static str,
}

impl Org {
    async fn new(tag: &'static str) -> Self {
        let app = TestApp::spawn().await;
        let seeded = app.seed_tenant(tag).await;
        Self {
            id: oid(&seeded.tenant_id),
            app,
            seeded,
            tag,
        }
    }

    /// The rules bind, and there is one: everybody may reach everybody.
    async fn with_one_rule(tag: &'static str) -> Self {
        let org = Self::new(tag).await;
        enforces(&org.app, &org.seeded, json!([{ "kind": "all_nodes" }])).await;
        org
    }

    fn rows(&self, name: &str) -> mongodb::Collection<Document> {
        self.app.db.collection(name)
    }

    /// A device of the admin's that joins as the `seed`th, and what its join brought it.
    async fn joins(&self, seed: u8) -> (Device, Vec<Value>) {
        self.joins_of(seed, &self.seeded.admin.id).await
    }

    async fn joins_of(&self, seed: u8, owner: &str) -> (Device, Vec<Value>) {
        let machine = format!("{}-{seed}", self.tag);
        let (agent, token) = enroll(&self.app, &self.seeded, &machine).await;
        let (agent, owner) = (doc! { "_id": oid(&agent) }, oid(owner));
        let agents = self.rows("agents");
        let owned = agents.update_one(agent, doc! { "$set": { "owner_user_id": owner } });
        assert_eq!(owned.await.unwrap().matched_count, 1, "its owner");
        let mut ws = connect_agent(&self.app, &token).await;
        join(&mut ws, seed).await;
        let about = brings(&mut ws).await;
        let node = live_node(&self.app, self.id, &machine).await;
        let node = node.id.expect("its id");
        (Device { ws, node }, about)
    }

    /// Bring the rule that matches into a form this server does not know, past the server. The
    /// rule as it was.
    async fn spoils(&self, mut of: Document) -> Document {
        of.insert("tenant_id", self.id);
        let rule = self.rows("overlay_policies").find_one(of).await.unwrap();
        let rule = rule.expect("the rule");
        let mut odd = rule.clone();
        odd.insert("sources", vec![doc! { "kind": "of_a_newer_form" }]);
        self.stores(&odd).await;
        rule
    }

    async fn stores(&self, rule: &Document) {
        let of = doc! { "_id": rule.get_object_id("_id").unwrap() };
        let rules = self.rows("overlay_policies");
        let done = rules.replace_one(of, rule).await.unwrap();
        assert_eq!(done.matched_count, 1);
    }

    /// The admin makes a rule for everybody that is switched off.
    async fn parks_a_rule(&self) {
        let rule = json!({
            "name": "parked", "enabled": false, "sources": [{ "kind": "all_nodes" }],
            "via": [{ "kind": "all_nodes" }], "destinations": [{ "cidr": "0.0.0.0/0" }],
        });
        let url = format!("/api/tenant/{}/overlay-acl", self.seeded.tenant_id);
        let post = self.app.auth_post(&url, &self.seeded.admin.access_token);
        let answer = post.json(&rule).send().await.unwrap();
        assert_eq!(answer.status().as_u16(), 200, "a rule that is switched off");
    }

    async fn sets_mode(&self, mode: &str) {
        let url = format!("/api/tenant/{}/overlay-acl/mode", self.seeded.tenant_id);
        let put = self.app.auth_put(&url, &self.seeded.admin.access_token);
        let answer = put.json(&json!({ "mode": mode })).send().await.unwrap();
        assert_eq!(answer.status().as_u16(), 200, "{mode}");
    }

    async fn network(&self) -> ObjectId {
        let networks = &self.app.state.network().overlay_networks;
        let network = networks.find_for_tenant(self.id).await.unwrap();
        network.and_then(|n| n.id).expect("its network")
    }

    /// Whether the `/derp` relay carries what the `from`th device sends the `to`th.
    async fn relays(&self, from: u8, to: u8) -> bool {
        let network = self.network().await;
        let tables = &self.app.state.network().derp_acl;
        let table = tables.get(&network).expect("a table").clone();
        assert!(table.enforcing());
        table.permits(&[from; 32], &[to; 32])
    }
}

fn lines_with(logged: &Logged, name: &str) -> Vec<String> {
    let text = logged.text();
    let lines = text.lines().filter(|line| line.contains(name));
    lines.map(str::to_string).collect()
}

/// The rule is named once as it begins to be skipped, and once more as that is over.
fn is_said(logged: &Logged, rule: &Document, over: usize) {
    let id = rule.get_object_id("_id").unwrap().to_hex();
    for (name, times) in [(SKIPPED, 1), (SKIP_ENDED, over)] {
        let said = lines_with(logged, name);
        assert_eq!(said.len(), times, "{name}: {said:?}");
        assert!(said.iter().all(|line| line.contains(&id)), "{said:?}");
    }
    let not_told = lines_with(logged, "overlay_not_told");
    assert!(not_told.is_empty(), "{not_told:?}");
}

/// The devices of two people, a rule for each of them, and the one for the second person's
/// cannot be read any more. They may reach nobody then, and that is told. The first person's may
/// still reach everybody, a device that joins gets its network, and the others hear of it.
#[tokio::test]
async fn a_rule_that_cannot_be_read_takes_its_own_access_and_no_more() {
    let org = Org::new("odd-rule-one").await;
    let (admin, member) = (&org.seeded.admin.id, &org.seeded.member.id);
    for person in [admin, member] {
        let theirs = json!([{ "kind": "user_id", "id": person }]);
        enforces(&org.app, &org.seeded, theirs).await;
    }
    let (mut a, _) = org.joins(1).await;
    let (mut b, _) = org.joins(2).await;
    let (mut c, list) = org.joins_of(3, member).await;
    assert_eq!(heard(&list), Heard::of(&[a.node, b.node], &[]), "control");
    a.hears().await;
    b.hears().await;

    let logged = Logged::default();
    let _log = logged.install_debug();
    let rule = org.spoils(doc! { "sources.id": oid(member) }).await;
    says_an_address(&mut a.ws, "198.51.100.9:41641").await;
    let (to_a, to_b, to_c) = (a.hears().await, b.hears().await, c.hears().await);
    assert_eq!(heard(&to_b), Heard::of(&[a.node, c.node], &[]), "{to_b:?}");
    assert_eq!(
        row_of(&to_b, a.node)["srflx_endpoints"],
        json!(["198.51.100.9:41641"])
    );
    assert_eq!(heard(&to_c), Heard::of(&[], &[a.node, b.node]), "{to_c:?}");
    assert_eq!(heard(&to_a), Heard::of(&[b.node, c.node], &[]), "{to_a:?}");
    // What the third device may send the first one is nothing. That is not "no rules".
    assert_eq!(row_of(&to_a, c.node)["ingress_rules"], json!([]));
    let from_b = &row_of(&to_a, b.node)["ingress_rules"];
    assert_eq!(from_b.as_array().map(Vec::len), Some(1), "{from_b}");

    let (d, list) = org.joins(4).await;
    assert_eq!(list[0]["t"], "rc:overlay.netmap");
    assert!(list[0]["self_ip"].is_string() && list[0]["network"]["cidr"].is_string());
    assert_eq!(heard(&list), Heard::of(&[a.node, b.node, c.node], &[]));
    assert_eq!(heard(&a.hears().await), Heard::of(&[d.node], &[]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[d.node], &[]));
    assert_eq!(heard(&c.hears().await), Heard::of(&[], &[d.node]));
    is_said(&logged, &rule, 0);
}

/// The only rule cannot be read: nobody sees anybody, on `/derp` neither, and it is never
/// everybody that sees everybody. It is the same with one beside it that is switched off. A
/// device that joins still has its place, with nobody in it. Once the admin switches the rules
/// off, all see each other.
#[tokio::test]
async fn an_org_whose_only_rule_cannot_be_read_has_rules_that_allow_nothing() {
    let org = Org::with_one_rule("odd-rule-only").await;
    let (mut a, _) = org.joins(1).await;
    let (mut b, list) = org.joins(2).await;
    assert_eq!(heard(&list), Heard::of(&[a.node], &[]), "control");
    assert!(org.relays(1, 2).await && org.relays(2, 1).await, "control");
    a.hears().await;

    let logged = Logged::default();
    let _log = logged.install_debug();
    let rule = org.spoils(Document::new()).await;
    says_an_address(&mut a.ws, "198.51.100.10:41641").await;
    let state = org.app.state.network();
    for known in [0, 1] {
        let (to_a, to_b) = (a.hears().await, b.hears().await);
        assert_eq!(heard(&to_a), Heard::of(&[], &[b.node]), "{known}: {to_a:?}");
        assert_eq!(heard(&to_b), Heard::of(&[], &[a.node]), "{known}: {to_b:?}");
        assert!(!org.relays(1, 2).await && !org.relays(2, 1).await);
        let view = NetworkView::read(state, org.id, org.network().await, false).await;
        let view = view.expect("a reading");
        assert!(view.acl().enforcing());
        assert_eq!(view.acl().policies.len(), known);
        for (to, about) in [(a.node, b.node), (b.node, a.node)] {
            let node = |id| view.node(id).expect("its node");
            assert!(view.row(node(to), node(about), true).is_none());
        }
        if known == 0 {
            org.parks_a_rule().await;
        }
    }

    let (mut d, list) = org.joins(3).await;
    assert_eq!(list[0]["t"], "rc:overlay.netmap");
    assert!(list[0]["self_ip"].is_string() && list[0]["network"]["cidr"].is_string());
    assert_eq!(list[0]["peers"], json!([]));
    assert_eq!(heard(&list).sees, BTreeSet::new());
    assert_eq!(heard(&a.hears().await), Heard::of(&[], &[d.node]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[], &[d.node]));
    is_said(&logged, &rule, 0);

    org.sets_mode("off").await;
    let (to_a, to_b, to_d) = (a.hears().await, b.hears().await, d.hears().await);
    assert_eq!(heard(&to_a), Heard::of(&[b.node, d.node], &[]));
    assert_eq!(heard(&to_b), Heard::of(&[a.node, d.node], &[]));
    assert_eq!(heard(&to_d), Heard::of(&[a.node, b.node], &[]));
    is_said(&logged, &rule, 1);
}

/// The rule is repaired in the database, and nobody tells the server. With the next reading,
/// whatever it is made for, all have back what the rule grants, and the alert is over.
#[tokio::test]
async fn a_rule_that_is_repaired_counts_again_with_the_next_reading() {
    let org = Org::with_one_rule("odd-rule-mended").await;
    let (mut a, _) = org.joins(1).await;
    let (mut b, _) = org.joins(2).await;
    let (mut c, list) = org.joins(3).await;
    assert_eq!(heard(&list), Heard::of(&[a.node, b.node], &[]), "control");
    a.hears().await;
    b.hears().await;

    let logged = Logged::default();
    let _log = logged.install_debug();
    let rule = org.spoils(Document::new()).await;
    says_an_address(&mut a.ws, "198.51.100.11:41641").await;
    assert_eq!(heard(&a.hears().await), Heard::of(&[], &[b.node, c.node]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[], &[a.node, c.node]));
    assert_eq!(heard(&c.hears().await), Heard::of(&[], &[a.node, b.node]));
    // The same row once more: nothing that is known is told again.
    says_an_address(&mut a.ws, "198.51.100.12:41641").await;
    assert_eq!(heard(&b.hears().await), Heard::of(&[], &[a.node]));
    is_said(&logged, &rule, 0);

    org.stores(&rule).await;
    says_an_address(&mut b.ws, "198.51.100.13:41641").await;
    let (to_a, to_b, to_c) = (a.hears().await, b.hears().await, c.hears().await);
    assert_eq!(heard(&to_a), Heard::of(&[b.node, c.node], &[]), "{to_a:?}");
    assert_eq!(heard(&to_b), Heard::of(&[a.node, c.node], &[]), "{to_b:?}");
    assert_eq!(heard(&to_c), Heard::of(&[a.node, b.node], &[]), "{to_c:?}");
    assert!(org.relays(1, 3).await && org.relays(3, 1).await);
    is_said(&logged, &rule, 1);
}

/// While the rules are off for the org, no rule is read, and such a row changes nothing.
#[tokio::test]
async fn a_rule_that_cannot_be_read_changes_nothing_while_the_rules_are_off() {
    let org = Org::with_one_rule("odd-rule-off").await;
    org.sets_mode("off").await;
    let (mut a, _) = org.joins(1).await;
    let (mut b, _) = org.joins(2).await;
    a.hears().await;
    let logged = Logged::default();
    let _log = logged.install_debug();
    org.spoils(Document::new()).await;
    says_an_address(&mut a.ws, "198.51.100.14:41641").await;
    assert_eq!(heard(&a.hears().await), Heard::of(&[b.node], &[]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[a.node], &[]));
    let (d, list) = org.joins(3).await;
    assert_eq!(heard(&list), Heard::of(&[a.node, b.node], &[]));
    assert_eq!(heard(&a.hears().await), Heard::of(&[d.node], &[]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[d.node], &[]));
    for name in ["overlay_rule_skip", "overlay_not_told"] {
        let said = lines_with(&logged, name);
        assert!(said.is_empty(), "{said:?}");
    }
}

/// Where the rules only warn, they hide nobody, and a rule that cannot be read is said there too:
/// it would be missed once they bind.
#[tokio::test]
async fn a_rule_that_cannot_be_read_hides_nobody_while_the_rules_only_warn() {
    let org = Org::with_one_rule("odd-rule-warn").await;
    org.sets_mode("warn").await;
    let (mut a, _) = org.joins(1).await;
    let (mut b, _) = org.joins(2).await;
    a.hears().await;
    let logged = Logged::default();
    let _log = logged.install_debug();
    let rule = org.spoils(Document::new()).await;
    says_an_address(&mut a.ws, "198.51.100.15:41641").await;
    assert_eq!(heard(&a.hears().await), Heard::of(&[b.node], &[]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[a.node], &[]));
    let (_, list) = org.joins(3).await;
    assert_eq!(heard(&list), Heard::of(&[a.node, b.node], &[]));
    is_said(&logged, &rule, 0);
}

/// Two places read the rules: the one that tells a device whom it may see, and the one that a
/// request for a relay is decided by. Both treat a rule that cannot be read the same way: it
/// grants nothing. So a pair that the list withholds gets no relay either.
#[tokio::test]
async fn both_places_that_read_the_rules_agree_on_one_that_cannot_be_read() {
    let org = Org::with_one_rule("odd-rule-both").await;
    let (mut a, _) = org.joins(1).await;
    let (mut b, _) = org.joins(2).await;
    a.hears().await;
    let wait = Duration::from_secs(3);
    relay_request(&mut a.ws, b.node).await;
    let grant = recv_t(&mut a.ws, "rc:overlay.relay_grant", wait).await;
    assert!(grant.is_some(), "control: the rule grants the pair");

    let rule = org.spoils(Document::new()).await;
    says_an_address(&mut a.ws, "198.51.100.16:41641").await;
    assert_eq!(heard(&a.hears().await), Heard::of(&[], &[b.node]));
    assert_eq!(heard(&b.hears().await), Heard::of(&[], &[a.node]));
    relay_request(&mut a.ws, b.node).await;
    let grant = recv_t(&mut a.ws, "rc:overlay.relay_grant", wait).await;
    assert!(grant.is_none(), "{grant:?}");
    let acl = load_acl(org.app.state.network(), org.id).await;
    assert_eq!(acl.mode, OverlayAclMode::Enforce);
    assert!(acl.policies.is_empty());

    org.stores(&rule).await;
    says_an_address(&mut a.ws, "198.51.100.17:41641").await;
    assert_eq!(heard(&a.hears().await), Heard::of(&[b.node], &[]));
    relay_request(&mut a.ws, b.node).await;
    let grant = recv_t(&mut a.ws, "rc:overlay.relay_grant", wait).await;
    assert!(grant.is_some(), "the rule grants the pair again");
}
