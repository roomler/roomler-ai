// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What the devices of an overlay network are told about each other, in one
//! order (#5564).
//!
//! Every message about other devices is made here. Whoever changes something
//! writes it to the database first and then hands in *who* changed, never a
//! row. One worker for each network takes what was handed in, reads the
//! network once ([`crate::network_view::NetworkView`]), sends each device that
//! has its socket on this pod one message, and then reads anew. A socket keeps
//! the order of what is pushed to it, so nothing that was read earlier can
//! follow something that was read later: a change was written before it was
//! handed in, and the reading that tells it began after that, on the primary.
//!
//! That holds for as long as nobody else makes these messages. A test at the
//! end of `teller/pass.rs` looks for one.
//!
//! **How often.** In a quiet network a pass starts at once. Two passes of one
//! network start at least [`Limits::gap`] apart, and what is handed in
//! meanwhile goes out together, so many devices that come back at once cost a
//! few readings and not one each.
//!
//! **What breaks, and what then.** A worker that stops telling would leave its
//! whole network without news, so each way to stop has an answer:
//! - A reading that fails, or takes longer than [`Limits::reading`]: what was
//!   taken is put back and tried again, after a second and then up to
//!   [`Limits::retry_most`] apart. Nobody is told anything that was not read.
//!   Who has left needs no reading, so that is said at once and waits for no
//!   next try.
//! - An access rule that is not in a form this server knows: it grants nothing,
//!   and everything else is told. An alert names it as that begins, every
//!   [`Limits::alert`] while it lasts, and as it is over. At that pace the
//!   network is read again for it, since nobody hands in that it was repaired.
//! - A pass that panics, or makes no step for [`Limits::still`]: it is ended,
//!   its turn is taken from it ([`Turn`]), and the worker starts the next one.
//!   The pass runs in a task of its own, so whatever holds it up does not hold
//!   up the worker that watches it.
//! - A worker that panics puts back what it held ([`Worker`]'s drop) and another
//!   one starts ([`Teller::start`]).
//!
//! Each of them is an alert (`overlay_not_told`): when it begins, then at most
//! every ten minutes, and once more when the devices are told again
//! (`overlay_told_again`).
//!
//! **On two pods.** Each pod tells the sockets it has. What they share is the
//! primary, and an event says that there is something to read: who changed
//! ([`announce`]), who was removed, or that the rules were edited
//! ([`apply_ctrl`]). Where events may have been missed, every network with
//! devices here is read, once in [`Limits::missed`] at most
//! ([`events_missed`]).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::{NodeRef, OverlayNode};
use roomler_ai_services::dao::{
    base::{DaoError, OddRow},
    network_reads::Unread,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, error, info, warn};

use crate::NetworkState;

mod announce;
mod pass;

pub(crate) use announce::Announcer;

/// One network, as everything here is keyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Net {
    pub tenant_id: ObjectId,
    pub network_id: ObjectId,
}

impl Net {
    fn of(node: &OverlayNode) -> Self {
        Self {
            tenant_id: node.tenant_id,
            network_id: node.network_id,
        }
    }
}

/// A pair in one order, whichever end names it.
fn pair_of(a: ObjectId, b: ObjectId) -> [ObjectId; 2] {
    if a <= b { [a, b] } else { [b, a] }
}

/// How many connections one reading uses at a time: its queries go out two by
/// two ([`crate::network_view::NetworkView::read`]).
const CONNECTIONS_A_READING: u32 = 2;

/// The driver's own pool size, where the settings name none.
const DRIVER_POOL: u32 = 10;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Between the starts of two passes of one network.
    gap: Duration,
    /// What one reading may take, from the moment it may start.
    reading: Duration,
    /// How long a pass may go without a step. A reading is one step, so this is
    /// more than a reading may take.
    still: Duration,
    /// After a pass that did not tell, doubled each time up to `retry_most`.
    retry: Duration,
    retry_most: Duration,
    /// How long a caller waits for what it handed in, and from when on a change
    /// that waited is an alert.
    late: Duration,
    /// Between two alerts about one network that say the same, and between two
    /// looks at an access rule that cannot be read.
    alert: Duration,
    /// Between two times that every network is told everything
    /// ([`Teller::tell_all`]).
    missed: Duration,
    /// How many networks are read at the same time.
    readings: usize,
}

impl Limits {
    /// Of a pool of `pool` connections, at most half are the readings': when a
    /// server is replaced, every network wakes at once, and so does everything
    /// else that needs the database.
    fn for_pool(pool: Option<u32>) -> Self {
        let half = pool.unwrap_or(DRIVER_POOL) / 2;
        Self {
            gap: Duration::from_millis(100),
            reading: Duration::from_secs(10),
            still: Duration::from_secs(15),
            retry: Duration::from_secs(1),
            retry_most: Duration::from_secs(30),
            late: Duration::from_secs(5),
            alert: Duration::from_secs(600),
            missed: Duration::from_secs(10),
            readings: (half / CONNECTIONS_A_READING).max(1) as usize,
        }
    }

    fn after(&self, rounds: u32) -> Duration {
        let doubled = 1u32 << rounds.saturating_sub(1).min(16);
        self.retry.saturating_mul(doubled).min(self.retry_most)
    }
}

/// A node that has left the network.
#[derive(Debug, Default, Clone)]
pub(crate) struct Gone {
    /// Its device, when the one who says so knows it.
    node_ref: Option<NodeRef>,
    /// The others were told already, ahead of a reading.
    said: bool,
}

/// What was handed in and not told yet: ids only. The rows are read when they
/// are told.
#[derive(Debug, Default, Clone)]
pub(crate) struct News {
    /// Nodes that changed.
    changed: HashSet<ObjectId>,
    /// Those of them that said so themselves: they are there, whatever their
    /// last heartbeat says.
    spoke: HashSet<ObjectId>,
    /// Nodes that wait for the full list.
    joined: HashSet<ObjectId>,
    gone: HashMap<ObjectId, Gone>,
    /// Pairs whose relay verdict changed.
    pairs: HashSet<[ObjectId; 2]>,
    /// What every device may see changed: tell each one all of it.
    everything: bool,
    /// Who may reach whom can have changed with it, so the `/derp` table is
    /// built anew.
    rules: bool,
}

impl News {
    fn is_empty(&self) -> bool {
        let Self {
            changed,
            spoke: _,
            joined,
            gone,
            pairs,
            everything,
            rules: _,
        } = self;
        !everything
            && changed.is_empty()
            && joined.is_empty()
            && gone.is_empty()
            && pairs.is_empty()
    }

    /// Everything about the network is news.
    fn all(&mut self) {
        self.everything = true;
        self.rules = true;
    }

    /// Take in what an earlier pass could not tell.
    fn put_back(&mut self, older: News) {
        self.changed.extend(older.changed);
        self.spoke.extend(older.spoke);
        self.joined.extend(older.joined);
        for (id, gone) in older.gone {
            self.gone.entry(id).or_insert(gone);
        }
        self.pairs.extend(older.pairs);
        self.everything |= older.everything;
        self.rules |= older.rules;
    }
}

/// A device on this pod whose queue was full, with what it has missed.
#[derive(Debug, Default, Clone)]
pub(crate) struct Behind {
    /// The full list, which it still waits for.
    list: bool,
    /// The nodes it was not told have left. What else it missed is in the next
    /// reading.
    gone: HashSet<ObjectId>,
}

/// A pass's right to push. It is taken from a pass that stands still before the
/// next one starts, so that nothing the old one still does reaches a socket
/// behind the new one's.
#[derive(Debug, Default)]
pub(crate) struct Turn {
    over: Mutex<bool>,
    /// Every step of the pass, for the one who watches it.
    steps: AtomicU64,
    /// Who got the full list in this pass.
    listed: Mutex<HashSet<ObjectId>>,
    /// Who has left was said ahead of a reading.
    gone_said: AtomicBool,
}

impl Turn {
    /// Do `push`, or `None` when the turn is over. The turn cannot end while a
    /// push runs, which takes no time: a socket's queue takes a message or
    /// refuses it.
    fn push<R>(&self, push: impl FnOnce() -> R) -> Option<R> {
        let over = held(&self.over);
        if *over {
            return None;
        }
        let done = push();
        self.steps.fetch_add(1, Ordering::Relaxed);
        Some(done)
    }

    fn step(&self) {
        self.steps.fetch_add(1, Ordering::Relaxed);
    }

    fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }

    fn note_listed(&self, id: ObjectId) {
        held(&self.listed).insert(id);
    }

    /// End the turn. `false` while a push runs and does not return: then nobody
    /// may push after it either.
    fn end(&self) -> bool {
        match self.over.try_lock() {
            Ok(mut over) => *over = true,
            Err(std::sync::TryLockError::Poisoned(over)) => *over.into_inner() = true,
            Err(std::sync::TryLockError::WouldBlock) => return false,
        }
        true
    }
}

/// A lock whose holder panicked is good: what these locks guard is whole after
/// each statement.
fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one pass has to do.
#[derive(Debug)]
pub(crate) struct Job {
    net: Net,
    news: News,
    behind: HashMap<ObjectId, Behind>,
    /// The network's devices at the last reading.
    devices: Arc<HashMap<ObjectId, NodeRef>>,
    /// The access rules that it could not read.
    odd_rules: HashSet<Option<ObjectId>>,
    /// The pass before this one did not tell.
    failing: bool,
    turn: Turn,
}

/// What one pass did.
#[derive(Debug, Default)]
pub(crate) struct Told {
    /// The network's devices in its reading.
    devices: HashMap<ObjectId, NodeRef>,
    /// The access rules that it could not read.
    odd_rules: Vec<OddRow>,
    /// Whose queue was full.
    behind: HashMap<ObjectId, Behind>,
    /// Devices with a socket on this pod.
    here: usize,
    lists: usize,
    sent: usize,
    not_here: usize,
    queue_full: usize,
}

/// What a pass is made of. The server's is [`NetworkState`]'s; the tests here
/// bring their own.
pub(crate) trait Work: Clone + Send + Sync + 'static {
    type Reading: Send + 'static;

    /// Read the network, for full lists too when `lists`.
    fn read(
        &self,
        net: Net,
        lists: bool,
    ) -> impl Future<Output = Result<Self::Reading, Unread>> + Send;

    /// Tell each device on this pod what the reading has for it.
    fn tell(&self, reading: Self::Reading, job: &Job) -> impl Future<Output = Told> + Send;

    /// The network could not be read. Who has left needs no reading: say it to
    /// the devices of the last one.
    fn tell_gone(&self, job: &Job);
}

/// Why a pass did not tell.
#[derive(Debug)]
enum Fault {
    /// Why, and the row that is the reason, if it is one.
    Unread(String, Option<ObjectId>),
    Panicked,
    StoodStill,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Unread(why, _) => write!(f, "the network could not be read: {why}"),
            Fault::Panicked => write!(f, "the pass panicked"),
            Fault::StoodStill => write!(f, "the pass stood still"),
        }
    }
}

#[derive(Default)]
struct Desk {
    news: News,
    /// Since when the oldest of the news waits.
    since: Option<Instant>,
    /// Who waits for them to be told.
    callers: Vec<oneshot::Sender<()>>,
    /// Something was handed in.
    came: Arc<Notify>,
    /// A worker tells this network.
    busy: bool,
    devices: Arc<HashMap<ObjectId, NodeRef>>,
    /// How many of them had a socket here at the last reading.
    here: usize,
    behind: HashMap<ObjectId, Behind>,
    last_start: Option<Instant>,
    /// Passes in a row that did not tell, and passes in a row that left somebody
    /// behind.
    failures: u32,
    left_behind: u32,
    /// No pass before this, after one that did not tell; and the next one for
    /// who is behind.
    again: Option<Instant>,
    /// The last alert that the network is not told, since it was told last.
    not_told: Option<Instant>,
    /// The last alert that it was told late.
    told_late: Option<Instant>,
    /// The access rules that the last reading could not read, each with the last
    /// alert about it; none was made while nobody was here.
    odd_rules: HashMap<Option<ObjectId>, Option<Instant>>,
}

impl Desk {
    /// Note the access rules that a reading could not read. The ones an alert is
    /// due for, and the ones an alert was made for that are over.
    fn note_odd_rules(
        &mut self,
        odd: &[OddRow],
        every: Duration,
    ) -> (Vec<OddRow>, Vec<Option<ObjectId>>) {
        let mut over = Vec::new();
        self.odd_rules.retain(|row, said| {
            let stays = odd.iter().any(|rule| rule.row == *row);
            if !stays && said.is_some() {
                over.push(*row);
            }
            stays
        });
        let mut due = Vec::new();
        for rule in odd {
            let said = self.odd_rules.entry(rule.row).or_default();
            if self.here > 0 && is_due(said, every) {
                due.push(rule.clone());
            }
        }
        (due, over)
    }

    /// When to read the network again for an access rule that could not be read,
    /// while somebody is here. Not before a reading that failed is due again.
    fn next_look(&self, every: Duration) -> Option<Instant> {
        let said = self.odd_rules.values().flatten().min()?;
        let again = self.again.filter(|_| self.failures > 0);
        (self.here > 0).then(|| again.map_or(*said + every, |again| again.max(*said + every)))
    }
}

/// Whether an alert is due after the one at `last`, and note it if so.
fn is_due(last: &mut Option<Instant>, every: Duration) -> bool {
    let due = last.is_none_or(|at| at.elapsed() >= every);
    if due {
        *last = Some(Instant::now());
    }
    due
}

/// When the next pass is due.
enum Next {
    /// Nothing waits.
    Leave,
    /// Then, unless something is handed in that makes it sooner.
    At(Instant, Arc<Notify>),
}

/// Events that may have been missed, for all networks together.
#[derive(Default)]
struct Missed {
    /// When every network was told everything for it the last time.
    told: Option<Instant>,
    /// It is due once more, as soon as [`Limits::missed`] is over.
    due: bool,
}

struct Inner {
    desks: Mutex<HashMap<Net, Desk>>,
    missed: Mutex<Missed>,
    readings: Arc<Semaphore>,
    limits: Limits,
}

/// The tellers of all networks on this pod.
#[derive(Clone)]
pub struct Teller(Arc<Inner>);

impl Teller {
    /// `pool`: the database's connections, as the settings have them.
    pub(crate) fn new(pool: Option<u32>) -> Self {
        Self::with(Limits::for_pool(pool))
    }

    fn with(limits: Limits) -> Self {
        Self(Arc::new(Inner {
            desks: Mutex::default(),
            missed: Mutex::default(),
            readings: Arc::new(Semaphore::new(limits.readings)),
            limits,
        }))
    }

    fn desks(&self) -> MutexGuard<'_, HashMap<Net, Desk>> {
        held(&self.0.desks)
    }

    /// Hand in what changed. It is told as soon as the network's turn comes.
    fn hand_in<W: Work>(&self, work: &W, net: Net, news: impl FnOnce(&mut News)) {
        self.at_the_desk(work, net, |desk| {
            news(&mut desk.news);
            desk.since.get_or_insert_with(Instant::now);
            desk.came.notify_one();
        });
    }

    /// Hand in what another pod announced. Where no device of the network is, there is
    /// nobody to tell, and nothing is read: a device that joins here later has its list
    /// from a reading that begins after this.
    fn heard<W: Work>(&self, work: &W, net: Net, news: impl FnOnce(&mut News)) {
        let told_here = self.desks().contains_key(&net);
        if told_here {
            self.hand_in(work, net, news);
        }
    }

    fn at_the_desk<W: Work>(&self, work: &W, net: Net, put: impl FnOnce(&mut Desk)) {
        let start = {
            let mut desks = self.desks();
            let desk = desks.entry(net).or_default();
            put(desk);
            !std::mem::replace(&mut desk.busy, true)
        };
        if start {
            self.start(work.clone(), net);
        }
    }

    /// Wait until everything handed in so far is told, for [`Limits::late`] at
    /// most: for a caller whose next step has to come after it for the devices
    /// too. Whether it was told; it will be, whatever the answer.
    async fn settled<W: Work>(&self, work: &W, net: Net) -> bool {
        let (caller, told) = oneshot::channel();
        self.at_the_desk(work, net, |desk| {
            desk.callers.push(caller);
            // The worker may wait for a later pass with nothing left to tell.
            desk.came.notify_one();
        });
        let told = timeout(self.0.limits.late, told).await;
        matches!(told, Ok(Ok(())))
    }

    /// One worker, and after one that panicked the next. A worker that is dropped
    /// is no reason for another one: then the server is ending.
    fn start<W: Work>(&self, work: W, net: Net) {
        let teller = self.clone();
        tokio::spawn(async move {
            loop {
                let worker = Worker {
                    teller: teller.clone(),
                    work: work.clone(),
                    net,
                    taken: None,
                };
                match tokio::spawn(worker.run()).await {
                    Err(e) if e.is_panic() => {}
                    _ => return,
                }
                let why = "the worker that tells it panicked, and another one starts";
                teller.say_not_told(net, &why, None);
                sleep(teller.0.limits.retry).await;
            }
        });
    }

    fn next(&self, net: Net) -> Next {
        let mut desks = self.desks();
        let Some(desk) = desks.get_mut(&net) else {
            return Next::Leave;
        };
        let now = Instant::now();
        if !desk.news.is_empty() {
            let gap = desk.last_start.map(|at| at + self.0.limits.gap);
            let left = desk.news.gone.values().any(|gone| !gone.said);
            let again = desk.again.filter(|_| desk.failures > 0 && !left);
            return Next::At(gap.max(again).unwrap_or(now), desk.came.clone());
        }
        // Whatever was handed in has been told.
        for caller in desk.callers.drain(..) {
            let _ = caller.send(());
        }
        if !desk.behind.is_empty() {
            return Next::At(desk.again.unwrap_or(now), desk.came.clone());
        }
        if let Some(look) = desk.next_look(self.0.limits.alert) {
            return Next::At(look, desk.came.clone());
        }
        desk.busy = false;
        // Nobody here to tell anything: the next join starts over. An access rule
        // that cannot be read stays noted, so that a device that comes and goes
        // does not repeat its alert.
        if desk.here == 0 && desk.odd_rules.is_empty() {
            desks.remove(&net);
        }
        Next::Leave
    }

    fn take(&self, net: Net) -> Taken {
        let mut desks = self.desks();
        let desk = desks.entry(net).or_default();
        desk.last_start = Some(Instant::now());
        Taken {
            job: Arc::new(Job {
                net,
                news: std::mem::take(&mut desk.news),
                behind: std::mem::take(&mut desk.behind),
                devices: desk.devices.clone(),
                odd_rules: desk.odd_rules.keys().copied().collect(),
                failing: desk.failures > 0,
                turn: Turn::default(),
            }),
            since: desk.since.take(),
            callers: std::mem::take(&mut desk.callers),
        }
    }

    fn told(&self, net: Net, taken: Taken, mut told: Told) {
        let waited = taken.since.map(|at| at.elapsed()).unwrap_or_default();
        let (again, late, (odd, over)) = {
            let mut desks = self.desks();
            let desk = desks.entry(net).or_default();
            desk.devices = Arc::new(std::mem::take(&mut told.devices));
            desk.here = told.here;
            desk.failures = 0;
            desk.behind = std::mem::take(&mut told.behind);
            if desk.behind.is_empty() {
                desk.left_behind = 0;
                desk.again = None;
            } else {
                desk.left_behind += 1;
                desk.again = Some(Instant::now() + self.0.limits.after(desk.left_behind));
            }
            let again = desk.not_told.take().is_some();
            let late = !again && waited > self.0.limits.late;
            (
                again,
                late && is_due(&mut desk.told_late, self.0.limits.alert),
                desk.note_odd_rules(&told.odd_rules, self.0.limits.alert),
            )
        };
        let Job { news, behind, .. } = &*taken.job;
        // #4402: one line for the pass, with its counts.
        debug!(
            pass = "network",
            network = %net.network_id,
            changed = news.changed.len(),
            joined = news.joined.len(),
            gone = news.gone.len(),
            pairs = news.pairs.len(),
            everything = news.everything,
            behind = behind.len(),
            lists = told.lists,
            sent = told.sent,
            not_here = told.not_here,
            queue_full = told.queue_full,
            odd_rules = told.odd_rules.len(),
            waited_ms = waited.as_millis() as u64,
            "overlay: delta fanned out"
        );
        for rule in odd {
            error!(
                network = %net.network_id,
                row = rule.row.map(tracing::field::display),
                why = %rule.why,
                alert = "overlay_rule_skipped",
                "overlay: an access rule is not in a form this server knows; it grants nothing, and the other rules stand"
            );
        }
        for row in over {
            info!(
                network = %net.network_id,
                row = row.map(tracing::field::display),
                alert = "overlay_rule_skip_ended",
                "overlay: an access rule is skipped no more: it can be read again, or it is gone, or the rules are off"
            );
        }
        if again {
            info!(
                network = %net.network_id,
                waited_ms = waited.as_millis() as u64,
                alert = "overlay_told_again",
                "overlay: the devices of a network are told of its changes again"
            );
        }
        if late {
            warn!(
                network = %net.network_id,
                waited_ms = waited.as_millis() as u64,
                alert = "overlay_told_late",
                "overlay: the devices of a network were told of a change late"
            );
        }
        for caller in taken.callers {
            // One that no longer waits.
            let _ = caller.send(());
        }
    }

    /// The pass did not tell: what it took waits again, ahead of what came
    /// since. Who got the full list keeps it, and hears the rest as a change.
    fn put_back(&self, net: Net, taken: Taken) {
        let mut news = taken.job.news.clone();
        let listed = held(&taken.job.turn.listed).clone();
        news.joined.retain(|id| !listed.contains(id));
        if taken.job.turn.gone_said.load(Ordering::Relaxed) {
            news.gone.values_mut().for_each(|gone| gone.said = true);
        }
        let mut desks = self.desks();
        let desk = desks.entry(net).or_default();
        desk.news.put_back(news);
        for (id, behind) in &taken.job.behind {
            let mut behind = behind.clone();
            behind.list &= !listed.contains(id);
            desk.behind.insert(*id, behind);
        }
        desk.since = [desk.since, taken.since].into_iter().flatten().min();
        let waiting = taken.callers.into_iter().filter(|c| !c.is_closed());
        desk.callers.extend(waiting);
        desk.failures += 1;
        desk.again = Some(Instant::now() + self.0.limits.after(desk.failures));
    }

    /// Say why a network is not told: an alert when that begins and then at
    /// most every [`Limits::alert`], a line of the log each time.
    fn say_not_told(&self, net: Net, why: &dyn std::fmt::Display, row: Option<ObjectId>) {
        let (failures, alert) = {
            let mut desks = self.desks();
            let desk = desks.entry(net).or_default();
            let due = is_due(&mut desk.not_told, self.0.limits.alert);
            (desk.failures, due)
        };
        let network = net.network_id;
        let row = row.map(tracing::field::display);
        if alert {
            error!(
                %network, row, failures, %why, alert = "overlay_not_told",
                "overlay: the devices of a network are not told of a change; trying again"
            );
        } else {
            warn!(%network, row, failures, %why, "overlay: the devices of a network are still not told");
        }
    }

    /// Tell every network on this pod everything: an event about any of them
    /// may have been missed.
    ///
    /// Each time costs a reading of every network here and a message to every
    /// device, and who misses events once is likely to miss more at once. So it
    /// is done at most every [`Limits::missed`], for all networks together. What
    /// is missed before that is over is read at its end, never left out.
    pub(crate) fn tell_all<W: Work>(&self, work: &W) {
        let wait = {
            let mut missed = held(&self.0.missed);
            if missed.due {
                // The reading that is due begins after now.
                return;
            }
            let since = missed.told.map(|at| at.elapsed());
            let wait = since.map_or(Duration::ZERO, |s| self.0.limits.missed.saturating_sub(s));
            if wait.is_zero() {
                missed.told = Some(Instant::now());
            } else {
                missed.due = true;
            }
            wait
        };
        if wait.is_zero() {
            return self.tell_all_now(work);
        }
        let (teller, work) = (self.clone(), work.clone());
        tokio::spawn(async move {
            sleep(wait).await;
            // Before the networks are handed in: what is missed from here on may
            // not be in their readings, and is due once more.
            *held(&teller.0.missed) = Missed {
                told: Some(Instant::now()),
                due: false,
            };
            teller.tell_all_now(&work);
        });
    }

    fn tell_all_now<W: Work>(&self, work: &W) {
        let nets: Vec<Net> = self.desks().keys().copied().collect();
        for net in nets {
            self.hand_in(work, net, News::all);
        }
    }
}

/// What a worker holds of a desk while a pass runs.
struct Taken {
    job: Arc<Job>,
    since: Option<Instant>,
    callers: Vec<oneshot::Sender<()>>,
}

/// The one who tells a network, for as long as something waits.
struct Worker<W: Work> {
    teller: Teller,
    work: W,
    net: Net,
    taken: Option<Taken>,
}

impl<W: Work> Worker<W> {
    async fn run(mut self) {
        loop {
            match self.teller.next(self.net) {
                Next::Leave => return,
                Next::At(at, came) => {
                    tokio::select! {
                        () = sleep_until(at) => {}
                        () = came.notified() => continue,
                    }
                }
            }
            // The wait for a place counts for no reading: with many networks
            // awake at once it may be longer than a reading may take.
            let readings = self.teller.0.readings.clone();
            let Ok(place) = readings.acquire_owned().await else {
                return;
            };
            self.pass(place).await;
        }
    }

    async fn pass(&mut self, place: OwnedSemaphorePermit) {
        let taken = self.teller.take(self.net);
        let job = taken.job.clone();
        self.taken = Some(taken);
        let limits = self.teller.0.limits;
        let one = one_pass(self.work.clone(), job.clone(), place, limits.reading);
        let mut one = tokio::spawn(one);
        let end = watched(&mut one, &job.turn, limits.still).await;
        let Some(taken) = self.taken.take() else {
            return;
        };
        match end {
            Ok(told) => self.teller.told(self.net, taken, told),
            Err(fault) => {
                let row = match &fault {
                    Fault::Unread(_, row) => *row,
                    Fault::Panicked | Fault::StoodStill => None,
                };
                self.teller.put_back(self.net, taken);
                self.teller.say_not_told(self.net, &fault, row);
            }
        }
    }
}

impl<W: Work> Drop for Worker<W> {
    /// It holds something only when it did not come to the end of a pass.
    fn drop(&mut self) {
        if let Some(taken) = self.taken.take() {
            taken.job.turn.end();
            self.teller.put_back(self.net, taken);
        }
    }
}

/// Read, then tell. The place among the readings is given back between the two.
async fn one_pass<W: Work>(
    work: W,
    job: Arc<Job>,
    place: OwnedSemaphorePermit,
    longest: Duration,
) -> Result<Told, Fault> {
    // The reading may take its time to fail as well.
    if job.failing {
        say_gone(&work, &job);
    }
    let reading = timeout(longest, work.read(job.net, job.needs_lists())).await;
    drop(place);
    job.turn.step();
    let unread = match reading {
        Ok(Ok(reading)) => return Ok(work.tell(reading, &job).await),
        Ok(Err(e)) => Some(e),
        Err(_) => None,
    };
    // Who has left is told without a reading, whatever became of this one.
    if !job.failing {
        say_gone(&work, &job);
    }
    let (why, row) = match &unread {
        // Trying again would find nothing either.
        Some(Unread::Failed(DaoError::NotFound)) => {
            warn!(network = %job.net.network_id, "overlay: there is no such network; only who left it is told");
            return Ok(Told::without_a_network(&job));
        }
        Some(e @ Unread::OddRow { row, .. }) => (e.to_string(), *row),
        Some(e) => (e.to_string(), None),
        None => (format!("no answer within {longest:?}"), None),
    };
    Err(Fault::Unread(why, row))
}

impl Told {
    /// The network's row is away. Its devices stay those of the last reading,
    /// for who leaves next, and with the last of them the desk goes.
    fn without_a_network(job: &Job) -> Self {
        let mut devices = HashMap::clone(&job.devices);
        devices.retain(|id, _| !job.news.gone.contains_key(id));
        Self {
            here: devices.len(),
            devices,
            ..Self::default()
        }
    }
}

/// Say who has left, ahead of a reading. Noted first: a pass that panics here
/// waits for its next try like any other.
fn say_gone<W: Work>(work: &W, job: &Job) {
    job.turn.gone_said.store(true, Ordering::Relaxed);
    work.tell_gone(job);
}

impl Job {
    fn needs_lists(&self) -> bool {
        !self.news.joined.is_empty() || self.behind.values().any(|b| b.list)
    }
}

/// The end of a pass, or its end made here when it stands still.
async fn watched(
    pass: &mut JoinHandle<Result<Told, Fault>>,
    turn: &Turn,
    still: Duration,
) -> Result<Told, Fault> {
    let mut seen = turn.steps();
    let mut alerted = None;
    loop {
        match timeout(still, &mut *pass).await {
            Ok(Ok(end)) => return end,
            Ok(Err(_)) => return Err(Fault::Panicked),
            Err(_) if turn.steps() != seen => seen = turn.steps(),
            Err(_) if turn.end() => {
                pass.abort();
                return Err(Fault::StoodStill);
            }
            Err(_) if is_due(&mut alerted, still * 40) => error!(
                alert = "overlay_not_told",
                "overlay: a push to a device's queue does not return; its network waits for it"
            ),
            Err(_) => {}
        }
    }
}

/// `node` joined: it gets the full list, and the others hear of it.
pub(crate) fn joined(state: &NetworkState, node: &OverlayNode) {
    let Some(id) = node.id else { return };
    state.teller.hand_in(state, Net::of(node), |news| {
        news.joined.insert(id);
        news.changed.insert(id);
        news.spoke.insert(id);
        news.rules = true;
    });
    announce::say(state, node, true, true);
}

/// `node` said something about itself, an address for one.
pub(crate) fn said(state: &NetworkState, node: &OverlayNode) {
    let Some(id) = node.id else { return };
    state.teller.hand_in(state, Net::of(node), |news| {
        news.changed.insert(id);
        news.spoke.insert(id);
    });
    announce::say(state, node, true, false);
}

/// `node`'s row changed and the node did not say it: its name, its routes, its
/// leave.
pub(crate) fn changed(state: &NetworkState, node: &OverlayNode) {
    let Some(id) = node.id else { return };
    state.teller.hand_in(state, Net::of(node), |news| {
        news.changed.insert(id);
        news.rules = true;
    });
    announce::say(state, node, false, true);
}

/// `node` has left the network for good.
pub(crate) fn gone(state: &NetworkState, node: &OverlayNode) {
    let Some(id) = node.id else { return };
    state.teller.hand_in(state, Net::of(node), |news| {
        let gone = Gone {
            node_ref: Some(node.node_ref.clone()),
            said: false,
        };
        news.gone.insert(id, gone);
    });
}

/// What the devices of a network may see changed.
pub(crate) fn everything(state: &NetworkState, tenant_id: ObjectId, network_id: ObjectId) {
    let net = Net {
        tenant_id,
        network_id,
    };
    state.teller.hand_in(state, net, News::all);
}

/// Wait until what was handed in about the network so far is told, for a few
/// seconds at most ([`Teller::settled`]).
pub(crate) async fn settled(state: &NetworkState, tenant_id: ObjectId, network_id: ObjectId) {
    let net = Net {
        tenant_id,
        network_id,
    };
    if !state.teller.settled(state, net).await {
        debug!(%network_id, "overlay: a change is not told yet; its caller goes on");
    }
}

/// The relay verdict of the pair changed: each end gets the other's row with
/// it, before the caller goes on.
pub(crate) async fn pair(state: &NetworkState, a: &OverlayNode, b: &OverlayNode) {
    let (Some(a_id), Some(b_id)) = (a.id, b.id) else {
        return;
    };
    state.teller.hand_in(state, Net::of(a), |news| {
        news.pairs.insert(pair_of(a_id, b_id));
    });
    settled(state, a.tenant_id, a.network_id).await;
}

/// #1186: an event of another pod's. It says that there is something to read
/// about a network, never what: this pod reads it for the sockets it has. An
/// event that cannot be read is dropped.
pub fn apply_ctrl(state: &NetworkState, ctrl: &serde_json::Value) {
    let id = |field: &str| {
        let hex = ctrl.get(field)?.as_str()?;
        ObjectId::parse_str(hex).ok()
    };
    let (Some(tenant_id), Some(network_id)) = (id("tenant_id"), id("network_id")) else {
        return;
    };
    let net = Net {
        tenant_id,
        network_id,
    };
    match ctrl.get("evt").and_then(|v| v.as_str()) {
        Some("overlay_removes") => {
            let Some(node_id) = id("node_id") else { return };
            state.teller.hand_in(state, net, |news| {
                news.gone.entry(node_id).or_default();
            });
        }
        Some("overlay_changed") => state.teller.hand_in(state, net, News::all),
        Some(announce::EVENT) if state.settings.overlay.announce => {
            let notice = announce::Notice::of(ctrl);
            state.teller.heard(state, net, |news| notice.put_in(news));
        }
        _ => {}
    }
}

/// Events of the other pods may have been missed: read every network that has
/// devices here, now or within a few seconds ([`Teller::tell_all`]).
pub fn events_missed(state: &NetworkState) {
    state.teller.tell_all(state);
}

/// Redis keeps no event for a pod that is not subscribed. When the subscription
/// is back, whatever was missed is read. It stays off for a second at least, so
/// looking twice a second sees each time it was away.
pub(crate) fn spawn_catch_up(state: NetworkState) {
    if state.redis_pubsub.is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut was = false;
        loop {
            sleep(Duration::from_millis(500)).await;
            let is = state.redis_sub_alive.load(Ordering::Relaxed);
            if is && !was {
                events_missed(&state);
            }
            was = is;
        }
    });
}

#[cfg(test)]
mod tests;
