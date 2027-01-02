// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What this pod was told about a network's devices, for the other pods (#5600).
//!
//! Each pod tells the devices that it holds ([`super`]), and a change comes in on one
//! pod: on the one that holds the device that joined, left or said an address. So that
//! pod announces it on Redis, after the change is written, and by ids only: a pod that
//! hears of it reads the network like for a change of its own. What was read from
//! another pod's event is never announced again.
//!
//! **How often.** The ids of a network are gathered for [`GATHER`] and go out in one
//! event, so a whole office that comes back costs the other pods a few readings. A pod
//! that holds no device of the network reads nothing ([`super::Teller::heard`]).
//!
//! **Redis is away.** The ids wait and are tried again, at most [`AGAIN_MOST`] apart.
//! More than [`IDS`] of one network are given up for one word: read all of it. A pod
//! whose own subscription was away reads everything by itself
//! ([`super::events_missed`]).
//!
//! **Pods of two versions.** One from before this drops the event without a word and
//! goes on as it did. `overlay.announce` turns both halves off.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::OverlayNode;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};
use tracing::debug;

use super::{Net, News, held};
use crate::NetworkState;

/// The event's name.
pub(super) const EVENT: &str = "overlay_nodes";

/// How long the ids of a network are gathered for one event.
const GATHER: Duration = Duration::from_millis(500);
/// How many ids of one network may wait.
const IDS: usize = 1_000;
/// Between two tries of an event that Redis did not take, doubled from [`GATHER`].
const AGAIN_MOST: Duration = Duration::from_secs(30);
/// How long it counts that a device has just said something. After that its heartbeats
/// say whether it is there.
const FRESH: Duration = Duration::from_secs(60);

/// What one event says.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    /// Nodes that changed.
    changed: HashSet<ObjectId>,
    /// Those of them that said so themselves ([`News::spoke`]).
    spoke: HashSet<ObjectId>,
    /// Who may reach whom can have changed with it ([`News::rules`]).
    rules: bool,
    /// The whole network is to be read: there was more than an event may hold.
    whole: bool,
}

impl Notice {
    fn is_empty(&self) -> bool {
        self.changed.is_empty() && !self.whole
    }

    fn add(&mut self, other: Notice) {
        self.whole |= other.whole;
        self.rules |= other.rules;
        if !self.whole {
            self.changed.extend(other.changed);
            self.spoke.extend(other.spoke);
            self.whole = self.changed.len() > IDS;
        }
        if self.whole {
            self.changed.clear();
            self.spoke.clear();
        }
    }

    /// The event's fields.
    fn fields(&self, net: Net) -> Value {
        let ids = |ids: &HashSet<ObjectId>| ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>();
        json!({
            "tenant_id": net.tenant_id.to_hex(),
            "network_id": net.network_id.to_hex(),
            "changed": ids(&self.changed),
            "spoke": ids(&self.spoke),
            "rules": self.rules,
            "whole": self.whole,
        })
    }

    /// An event of another pod's. What is not an id is left out.
    pub(super) fn of(event: &Value) -> Self {
        let ids = |field: &str| -> HashSet<ObjectId> {
            let ids = event.get(field).and_then(Value::as_array);
            let ids = ids.into_iter().flatten().filter_map(Value::as_str);
            ids.filter_map(|id| ObjectId::parse_str(id).ok()).collect()
        };
        let is = |field: &str| event.get(field).and_then(Value::as_bool) == Some(true);
        let mut notice = Self::default();
        notice.add(Self {
            changed: ids("changed"),
            spoke: ids("spoke"),
            rules: is("rules"),
            whole: is("whole"),
        });
        notice
    }

    /// What it says, among what is to be told here.
    pub(super) fn put_in(self, news: &mut News) {
        if self.whole {
            news.all();
        }
        news.changed.extend(self.changed);
        news.spoke.extend(self.spoke);
        news.rules |= self.rules;
    }
}

/// Sends an event to the other pods. The server's is [`NetworkState`]'s.
pub(crate) trait Post: Clone + Send + Sync + 'static {
    /// Whether it was taken.
    fn post(&self, net: Net, notice: &Notice) -> impl Future<Output = bool> + Send;
}

impl Post for NetworkState {
    async fn post(&self, net: Net, notice: &Notice) -> bool {
        let sent = roomler_ai_mod_fleet::ctrl::try_publish_rc_ctrl(self, EVENT, notice.fields(net));
        match sent.await {
            Ok(()) => true,
            Err(e) => {
                debug!(network = %net.network_id, %e, "overlay: a change is not announced to the other pods yet");
                false
            }
        }
    }
}

/// What waits for one network. Its entry is there for as long as somebody sends for it.
#[derive(Default)]
struct Outbox {
    notice: Notice,
    /// Since when the oldest of it waits.
    since: Option<Instant>,
}

/// What waits to be announced, of all networks.
#[derive(Clone, Default)]
pub(crate) struct Announcer(Arc<Mutex<HashMap<Net, Outbox>>>);

impl Announcer {
    /// The other pods hear of `notice` with the network's next event.
    pub fn say<P: Post>(&self, post: &P, net: Net, notice: Notice) {
        let sent_for = {
            let mut boxes = held(&self.0);
            let sent_for = boxes.contains_key(&net);
            let outbox = boxes.entry(net).or_default();
            outbox.notice.add(notice);
            outbox.since.get_or_insert_with(Instant::now);
            sent_for
        };
        if !sent_for {
            tokio::spawn(send_all(self.clone(), post.clone(), net));
        }
    }

    /// What waits for `net`. `None` once nothing does, and then nobody sends for it.
    fn take(&self, net: Net) -> Option<(Notice, Instant)> {
        let mut boxes = held(&self.0);
        let Outbox { notice, since } = std::mem::take(boxes.get_mut(&net)?);
        if notice.is_empty() {
            boxes.remove(&net);
            return None;
        }
        Some((notice, since.unwrap_or_else(Instant::now)))
    }

    fn put_back(&self, net: Net, notice: Notice, since: Instant) {
        let mut boxes = held(&self.0);
        let outbox = boxes.entry(net).or_default();
        outbox.notice.add(notice);
        outbox.since = Some(since);
    }
}

/// Send what waits for one network, until nothing does.
async fn send_all<P: Post>(announcer: Announcer, post: P, net: Net) {
    let mut wait = GATHER;
    loop {
        sleep(wait).await;
        let Some((mut notice, since)) = announcer.take(net) else {
            return;
        };
        if since.elapsed() > FRESH {
            notice.spoke.clear();
        }
        if post.post(net, &notice).await {
            wait = GATHER;
        } else {
            announcer.put_back(net, notice, since);
            wait = (wait * 2).min(AGAIN_MOST);
        }
    }
}

/// `node` changed here. `spoke`: it said so itself, so it is there.
pub(super) fn say(state: &NetworkState, node: &OverlayNode, spoke: bool, rules: bool) {
    if !state.settings.overlay.announce || state.redis_pubsub.is_none() {
        return;
    }
    let Some(id) = node.id else { return };
    let changed = HashSet::from([id]);
    let notice = Notice {
        spoke: if spoke {
            changed.clone()
        } else {
            HashSet::new()
        },
        changed,
        rules,
        whole: false,
    };
    let announcer = &state.announcer;
    announcer.say(state, Net::of(node), notice);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Redis, as a cell wants it.
    #[derive(Clone, Default)]
    struct Redis {
        away: Arc<AtomicBool>,
        took: Arc<Mutex<Vec<Notice>>>,
        tries: Arc<Mutex<Vec<Instant>>>,
    }

    impl Post for Redis {
        async fn post(&self, _net: Net, notice: &Notice) -> bool {
            held(&self.tries).push(Instant::now());
            let there = !self.away.load(Ordering::SeqCst);
            if there {
                held(&self.took).push(notice.clone());
            }
            there
        }
    }

    impl Redis {
        fn took(&self) -> Vec<Notice> {
            held(&self.took).clone()
        }
    }

    fn net() -> Net {
        Net {
            tenant_id: ObjectId::new(),
            network_id: ObjectId::new(),
        }
    }

    fn joined(id: ObjectId) -> Notice {
        Notice {
            changed: HashSet::from([id]),
            spoke: HashSet::from([id]),
            rules: true,
            whole: false,
        }
    }

    fn left(id: ObjectId) -> Notice {
        Notice {
            spoke: HashSet::new(),
            ..joined(id)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn many_that_come_together_are_one_event_and_nobody_sends_for_ever() {
        let (announcer, redis, net) = (Announcer::default(), Redis::default(), net());
        let ids: HashSet<ObjectId> = (0..300).map(|_| ObjectId::new()).collect();
        for id in &ids {
            announcer.say(&redis, net, joined(*id));
        }
        sleep(GATHER * 2).await;
        let took = redis.took();
        assert_eq!(took.len(), 1, "one event");
        assert_eq!(took[0].changed, ids);
        assert!(took[0].rules && !took[0].whole);
        sleep(GATHER * 2).await;
        assert!(held(&announcer.0).is_empty(), "nobody sends for it now");

        let later = ObjectId::new();
        announcer.say(&redis, net, left(later));
        sleep(GATHER * 2).await;
        assert_eq!(redis.took()[1], left(later));
    }

    #[tokio::test(start_paused = true)]
    async fn what_redis_did_not_take_is_tried_again_less_and_less_often() {
        let (announcer, redis, net) = (Announcer::default(), Redis::default(), net());
        redis.away.store(true, Ordering::SeqCst);
        let (first, second) = (ObjectId::new(), ObjectId::new());
        announcer.say(&redis, net, joined(first));
        sleep(Duration::from_secs(20)).await;
        announcer.say(&redis, net, left(second));
        sleep(Duration::from_secs(600)).await;
        let tries = held(&redis.tries).len();
        assert!((20..=30).contains(&tries), "{tries} tries in ten minutes");

        redis.away.store(false, Ordering::SeqCst);
        sleep(AGAIN_MOST).await;
        let took = redis.took();
        assert_eq!(took.len(), 1);
        assert_eq!(took[0].changed, HashSet::from([first, second]));
        assert!(
            took[0].spoke.is_empty(),
            "ten minutes later it is no news that a device said something"
        );
    }

    /// Redis is away while a large network comes and goes.
    #[tokio::test(start_paused = true)]
    async fn more_than_may_wait_is_one_word_for_the_whole_network() {
        let (announcer, redis, net) = (Announcer::default(), Redis::default(), net());
        redis.away.store(true, Ordering::SeqCst);
        for _ in 0..3 * IDS {
            announcer.say(&redis, net, joined(ObjectId::new()));
        }
        assert!(held(&announcer.0)[&net].notice.changed.len() <= IDS);
        redis.away.store(false, Ordering::SeqCst);
        sleep(AGAIN_MOST).await;
        let took = redis.took();
        assert_eq!(took.len(), 1);
        assert!(took[0].whole && took[0].changed.is_empty());
    }

    #[test]
    fn an_event_says_the_same_on_the_other_pod() {
        let net = net();
        let mut notice = joined(ObjectId::new());
        notice.add(left(ObjectId::new()));
        assert_eq!(Notice::of(&notice.fields(net)), notice);
        let whole = Notice {
            whole: true,
            ..Notice::default()
        };
        assert_eq!(Notice::of(&whole.fields(net)), whole);
        // What a pod of another version may send.
        let odd = json!({ "changed": ["no id", 7], "spoke": null, "whole": "yes" });
        assert!(Notice::of(&odd).is_empty());
    }
}
