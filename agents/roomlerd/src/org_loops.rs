// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5343 — the one owner of the additional organizations' signaling loops.
//!
//! A device that belongs to several organizations runs one signaling loop for
//! each. The loops of the `[[orgs]]` entries begin at the daemon's start, at a
//! join, and at a change of how the org takes part in its mesh. All of them
//! begin here ([`OrgLoops::run`]), so all of them can be stopped here.
//!
//! Until #5343 only a joined org's loop had a stop of its own. A change to an
//! org that was there when the daemon started began a second loop beside the
//! first. Two loops on one enrollment replace each other on the server, every
//! minute or few, for as long as the daemon runs: each time the org's remote
//! sessions and forwards ended, and the network followed the loop that was up.
//!
//! What holds now, for each org by itself:
//! - **One loop at most.** The next one begins only once the one before it has
//!   ended and what it held of the network is free: the overlay runtime, the
//!   interface, the SOCKS port ([`EndNetwork`]).
//! - **Never none by a change.** The next one is owed from the moment the old
//!   one is told to stop. Of several changes in a row, the last one runs.
//! - **Nobody else hears of it.** The other orgs' loops, the primary's
//!   included, are not touched.
//!
//! The primary's loop is not here. It ends with the daemon, its end is what
//! ends the daemon (an update, a restart), and nothing replaces it in-process.
//! A server that refuses the primary ends the daemon only when no loop here
//! runs ([`OrgLoops::none_runs`], #5646, `primary_refused`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{Instrument, info, warn};

use crate::config::{AgentConfig, OrgEntry};
use crate::signaling::AbortOnDrop;

/// Starts an org's signaling loop on the config it is given, and returns its
/// task. The loop ends soon after the `true` on the channel, or by itself when
/// the server refuses the enrollment.
pub type StartLoop =
    dyn Fn(OrgEntry, AgentConfig, watch::Receiver<bool>) -> JoinHandle<()> + Send + Sync;

/// Ends what the org of this tenant holds of the network in this process, and
/// returns when it is free (`overlay::end_org`).
pub type EndNetwork = dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync;

/// How long a change waits for the old loop to end. A loop needs up to 5 s for
/// a session that does not close (`signaling::PEER_CLOSE_BUDGET`) and 2 s for a
/// goodbye that nobody answers, on top of what it is doing when it is told.
///
/// ⚠️ A loop that takes longer is left to end by itself, never aborted: it holds
/// WebRTC peers, and one that is dropped and not closed keeps its UDP sockets.
/// It has its stop, so it dials nobody any more.
const LOOP_ENDS_WITHIN: Duration = Duration::from_secs(15);

/// An enrollment: the server it is with, and the tenant there. The label is no
/// part of it: `org rm` and a new join can give an enrollment another one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Enrollment {
    server_url: String,
    tenant_id: String,
}

/// One org's loop, or one that waits for the loop before it to end.
struct Place {
    label: String,
    enrollment: Enrollment,
    /// `true` once this loop is to end, or has ended.
    stop: watch::Sender<bool>,
    /// Closes when the loop has ended and its network is free.
    ended: watch::Receiver<()>,
    task: JoinHandle<()>,
}

impl Place {
    /// Its loop is up, or will be once the one before it has ended. Not for a
    /// loop that was told to stop, and not for one the server has refused.
    fn runs(&self) -> bool {
        !*self.stop.borrow() && !self.task.is_finished()
    }
}

/// The loops of the `[[orgs]]` entries. See the module.
pub struct OrgLoops {
    primary: Enrollment,
    shutdown: watch::Receiver<bool>,
    start: Arc<StartLoop>,
    end_network: Arc<EndNetwork>,
    /// `None` once the daemon's stop has taken the tasks ([`Self::close`]).
    places: Mutex<Option<Vec<Place>>>,
}

impl OrgLoops {
    /// `primary` is the enrollment this daemon runs as, and `shutdown` its own
    /// stop, which ends every loop here.
    pub fn new(
        primary: &AgentConfig,
        shutdown: watch::Receiver<bool>,
        start: Box<StartLoop>,
        end_network: Box<EndNetwork>,
    ) -> Self {
        Self {
            primary: Enrollment {
                server_url: primary.server_url.clone(),
                tenant_id: primary.tenant_id.clone(),
            },
            shutdown,
            start: start.into(),
            end_network: end_network.into(),
            places: Mutex::new(Some(Vec::new())),
        }
    }

    /// Runs `org`'s loop on `cfg`, in the place of the one that may run for it.
    /// It returns at once: the old loop is told to stop, and the new one begins
    /// when that has ended. Returns whether a loop on `cfg` is up or will be;
    /// `false` when the daemon stops.
    ///
    /// ⚠️ Orders that belong together come in their order: a caller that wrote
    /// `cfg` to the file calls this before it lets the config's lock go, or the
    /// file and the loop can differ.
    pub fn run(&self, org: OrgEntry, cfg: AgentConfig) -> bool {
        let enrollment = enrollment_of(&org);
        if enrollment == self.primary {
            // `org set-primary` on a running daemon puts the enrollment it runs
            // as into `[[orgs]]`. Its loop is the primary's until the restart.
            warn!(
                org = %org.label,
                "org loops: this is the enrollment the daemon runs as; no second loop for it"
            );
            return false;
        }
        let mut places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        let Some(places) = places.as_mut() else {
            return false;
        };
        if *self.shutdown.borrow() {
            return false;
        }
        places.retain(|p| !p.task.is_finished());
        // The same label under another enrollment is an entry that is gone from
        // the file (`org rm`, then a join): its loop ends too. The label names
        // the loop's watchdog pump and its rows.
        let mut before = Vec::new();
        for old in places
            .iter()
            .filter(|p| p.enrollment == enrollment || p.label == org.label)
        {
            if !old.stop.send_replace(true) {
                info!(
                    org = %old.label,
                    "org loops: stopping the org's loop; the next one begins when it has ended"
                );
            }
            before.push(old.ended.clone());
        }
        let (stop, stopped) = watch::channel(false);
        let (ends, ended) = watch::channel(());
        let span = tracing::info_span!("org", label = %org.label);
        let label = org.label.clone();
        let task = Turn {
            tenant: org.tenant_id.clone(),
            org,
            cfg,
            before,
            stop: stop.clone(),
            stopped,
            shutdown: self.shutdown.clone(),
            start: self.start.clone(),
            end_network: self.end_network.clone(),
            _ends: ends,
        };
        places.push(Place {
            label,
            enrollment,
            stop,
            ended,
            task: tokio::spawn(task.serve().instrument(span)),
        });
        true
    }

    /// Whether a loop runs for this enrollment, or will once the one before it
    /// has ended. `false` for one the server has refused, which ended by itself.
    pub fn runs(&self, org: &OrgEntry) -> bool {
        let enrollment = enrollment_of(org);
        let places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        places
            .iter()
            .flatten()
            .any(|p| p.enrollment == enrollment && p.runs())
    }

    /// #5646 — whether a loop runs here for any organization, or will once the one
    /// before it has ended: the daemon serves somebody beside the primary.
    pub fn any_runs(&self) -> bool {
        let places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        places.iter().flatten().any(Place::runs)
    }

    /// #5646 — returns when [`Self::any_runs`] says no. A loop that is replaced
    /// meanwhile, and one that a join begins, count as the ones of before.
    pub async fn none_runs(&self) {
        loop {
            let running: Vec<watch::Receiver<()>> = {
                let places = self.places.lock().unwrap_or_else(|e| e.into_inner());
                let up = places.iter().flatten().filter(|p| p.runs());
                up.map(|p| p.ended.clone()).collect()
            };
            if running.is_empty() {
                return;
            }
            for mut ended in running {
                // An error is the end: nothing is ever sent on it.
                while ended.changed().await.is_ok() {}
            }
            // A task that broke is finished a moment after its channel closes.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The daemon stops: every loop's task, those that were replaced and are
    /// still ending included, for the caller to wait for and to abort
    /// (`runtime_exit::other_loops_end`). Nothing starts here afterwards.
    pub fn close(&self) -> Vec<JoinHandle<()>> {
        let mut places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        let taken = places.take().unwrap_or_default();
        taken.into_iter().map(|p| p.task).collect()
    }
}

fn enrollment_of(org: &OrgEntry) -> Enrollment {
    Enrollment {
        server_url: org.server_url.clone(),
        tenant_id: org.tenant_id.clone(),
    }
}

/// One [`OrgLoops::run`], from its order to the end of its loop.
struct Turn {
    tenant: String,
    org: OrgEntry,
    cfg: AgentConfig,
    before: Vec<watch::Receiver<()>>,
    stop: watch::Sender<bool>,
    stopped: watch::Receiver<bool>,
    shutdown: watch::Receiver<bool>,
    start: Arc<StartLoop>,
    end_network: Arc<EndNetwork>,
    /// Dropped last, however this task ends: what [`Place::ended`] waits for.
    _ends: watch::Sender<()>,
}

impl Turn {
    async fn serve(mut self) {
        for mut old in std::mem::take(&mut self.before) {
            // An error is the end: nothing is ever sent on it.
            while old.changed().await.is_ok() {}
        }
        // A newer order came while this one waited, or the daemon stops.
        if *self.stopped.borrow() || *self.shutdown.borrow() {
            return;
        }
        let (tell, told) = watch::channel(false);
        // Aborted with this task, which only the end of the daemon's stop does.
        let mut running = AbortOnDrop((self.start)(self.org.clone(), self.cfg.clone(), told));
        let by_itself = tokio::select! {
            ended = &mut running.0 => Some(ended),
            // An error is a daemon that is gone.
            _ = self.shutdown.wait_for(|stop| *stop) => None,
            _ = self.stopped.wait_for(|stop| *stop) => None,
        };
        if let Some(ended) = by_itself {
            // The server refused the enrollment, or the loop broke. From here on
            // [`OrgLoops::runs`] says no, and a join starts it again.
            self.stop.send_replace(true);
            if let Err(e) = ended {
                tracing::error!(error = %e, "org loops: the org's loop broke");
            }
            self.free_network().await;
            return;
        }
        tell.send_replace(true);
        if *self.shutdown.borrow() {
            // As long as the stop's budget lets it (`runtime_exit`).
            let _ = (&mut running.0).await;
            return;
        }
        if tokio::time::timeout(LOOP_ENDS_WITHIN, &mut running.0)
            .await
            .is_err()
        {
            warn!(
                waited_secs = LOOP_ENDS_WITHIN.as_secs(),
                "org loops: the org's old loop has not ended in time; the next one begins, and \
                 the old one dials no more"
            );
            tokio::spawn(async move {
                let _ = (&mut running.0).await;
            });
        }
        self.free_network().await;
    }

    /// Not at the daemon's stop: the process ends, and takes it along.
    async fn free_network(&mut self) {
        let free = (self.end_network)(self.tenant.clone());
        tokio::select! {
            biased;
            _ = self.shutdown.wait_for(|stop| *stop) => {}
            () = free => {}
        }
    }
}

/// Loops that hold nothing and say when they begin and end, for the tests here
/// and those of a pushed join (`org_join`).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::HashMap;

    /// By tenant: how many loops are up, and how many were at once at most.
    type Up = Arc<Mutex<HashMap<String, (usize, usize)>>>;

    /// A loop that is up, for as long as its task has this.
    struct IsUp(Up, String);

    impl IsUp {
        fn of(up: &Up, tenant: &str) -> Self {
            let mut all = up.lock().unwrap();
            let (now, most) = all.entry(tenant.to_string()).or_default();
            *now += 1;
            *most = (*most).max(*now);
            Self(up.clone(), tenant.to_string())
        }
    }

    impl Drop for IsUp {
        fn drop(&mut self) {
            self.0.lock().unwrap().get_mut(&self.1).unwrap().0 -= 1;
        }
    }

    pub(crate) struct Seen {
        pub(crate) loops: Arc<OrgLoops>,
        pub(crate) shutdown: watch::Sender<bool>,
        said: Arc<Mutex<Vec<String>>>,
        up: Up,
        refused: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    }

    pub(crate) fn entry(label: &str, tenant: &str) -> OrgEntry {
        toml::from_str(&format!(
            "label = {label:?}\nserver_url = \"https://example.invalid\"\nagent_token = \"token\"\n\
             agent_id = \"agent-{label}\"\ntenant_id = {tenant:?}\n"
        ))
        .expect("an [[orgs]] entry")
    }

    /// The device's config, as the enrollment of tenant `t0`, and an org's from it.
    pub(crate) fn device() -> AgentConfig {
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = "https://example.invalid".into();
        cfg.tenant_id = "t0".into();
        cfg
    }

    impl Seen {
        /// `ends_after`: how long a loop goes on once it is told to stop.
        pub(crate) fn new(primary: &AgentConfig, ends_after: Duration) -> Self {
            let (shutdown, stops) = watch::channel(false);
            let said: Arc<Mutex<Vec<String>>> = Default::default();
            let up: Up = Default::default();
            let refused: Arc<Mutex<HashMap<String, watch::Sender<bool>>>> = Default::default();
            let start = {
                let (said, up, refused) = (said.clone(), up.clone(), refused.clone());
                move |org: OrgEntry, cfg: AgentConfig, mut stop: watch::Receiver<bool>| {
                    let (said, up) = (said.clone(), up.clone());
                    let (refuse, mut refusal) = watch::channel(false);
                    refused
                        .lock()
                        .unwrap()
                        .insert(org.tenant_id.clone(), refuse);
                    let net = if cfg.derived_netstack { "on" } else { "off" };
                    tokio::spawn(async move {
                        said.lock().unwrap().push(format!("{} up {net}", org.label));
                        let is_up = IsUp::of(&up, &org.tenant_id);
                        let told = tokio::select! {
                            _ = stop.wait_for(|stop| *stop) => true,
                            _ = refusal.wait_for(|refused| *refused) => false,
                        };
                        if told {
                            tokio::time::sleep(ends_after).await;
                        }
                        drop(is_up);
                        said.lock().unwrap().push(format!("{} down", org.label));
                    })
                }
            };
            let end_network = {
                let said = said.clone();
                move |tenant: String| -> BoxFuture<'static, ()> {
                    let said = said.clone();
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        said.lock().unwrap().push(format!("{tenant} free"));
                    })
                }
            };
            Self {
                loops: Arc::new(OrgLoops::new(
                    primary,
                    stops,
                    Box::new(start),
                    Box::new(end_network),
                )),
                shutdown,
                said,
                up,
                refused,
            }
        }

        /// A config of the org's whose loop says `on` for its network, or `off`.
        pub(crate) fn run(&self, org: &OrgEntry, net: &str) -> bool {
            let mut cfg = device().for_org(org);
            cfg.derived_netstack = net == "on";
            self.loops.run(org.clone(), cfg)
        }

        /// The server refuses the tenant's enrollment: its loop ends by itself.
        pub(crate) fn refuse(&self, tenant: &str) {
            self.refused.lock().unwrap()[tenant].send_replace(true);
        }

        /// What was said since the last call, once all has settled.
        pub(crate) async fn said(&self) -> Vec<String> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            std::mem::take(&mut *self.said.lock().unwrap())
        }

        /// How many loops of the tenant are up, and how many were at most.
        pub(crate) fn up(&self, tenant: &str) -> (usize, usize) {
            self.up
                .lock()
                .unwrap()
                .get(tenant)
                .copied()
                .unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Seen, device, entry};
    use super::*;

    const SOON: Duration = Duration::from_millis(200);

    /// The bug itself: the loop of an org that was there at the daemon's start
    /// is replaced by a change, and its network is free before the next begins.
    #[tokio::test(start_paused = true)]
    async fn a_change_replaces_the_loop_of_an_org_from_the_start() {
        let seen = Seen::new(&device(), SOON);
        let (acme, other) = (entry("acme", "t1"), entry("other", "t2"));
        assert!(seen.run(&acme, "off"));
        assert!(seen.run(&other, "off"));
        assert_eq!(seen.said().await, ["acme up off", "other up off"]);

        assert!(seen.run(&acme, "on"));
        assert!(seen.loops.runs(&acme), "one is owed from the order on");
        assert_eq!(seen.said().await, ["acme down", "t1 free", "acme up on"]);
        assert_eq!(seen.up("t1"), (1, 1));
        assert_eq!(seen.up("t2"), (1, 1), "nobody else hears of it");

        assert!(seen.run(&acme, "off"));
        assert_eq!(seen.said().await, ["acme down", "t1 free", "acme up off"]);
        assert_eq!(seen.up("t1"), (1, 1));
    }

    /// Changes that come while the one before is under way: the last one runs,
    /// and what never began is never stopped.
    #[tokio::test(start_paused = true)]
    async fn of_changes_in_a_row_the_last_one_runs() {
        let seen = Seen::new(&device(), SOON);
        let acme = entry("acme", "t1");
        seen.run(&acme, "off");
        seen.said().await;

        for net in ["on", "off", "on", "off"] {
            assert!(seen.run(&acme, net));
        }
        assert_eq!(seen.said().await, ["acme down", "t1 free", "acme up off"]);

        // One while the old loop's network is let go.
        seen.run(&acme, "off");
        tokio::time::sleep(SOON + Duration::from_millis(50)).await;
        seen.run(&acme, "on");
        assert_eq!(seen.said().await, ["acme down", "t1 free", "acme up on"]);
        assert_eq!(seen.up("t1"), (1, 1));
    }

    /// The org removed the device, so its loop ended by itself. It holds no
    /// network then, nothing begins by itself, and a join begins it again.
    #[tokio::test(start_paused = true)]
    async fn a_loop_that_was_refused_is_over_until_the_next_join() {
        let seen = Seen::new(&device(), SOON);
        let acme = entry("acme", "t1");
        assert!(!seen.loops.runs(&acme), "not one yet");
        seen.run(&acme, "on");
        seen.said().await;
        assert!(seen.loops.runs(&acme));

        seen.refuse("t1");
        assert_eq!(seen.said().await, ["acme down", "t1 free"]);
        assert!(!seen.loops.runs(&acme));

        assert!(seen.run(&acme, "on"));
        assert_eq!(seen.said().await, ["acme up on"]);
        assert!(seen.loops.runs(&acme));
    }

    /// An old loop that does not end holds the change up, but not for good. It
    /// is never aborted, for it may hold a peer that is not closed yet.
    #[tokio::test(start_paused = true)]
    async fn a_loop_that_does_not_end_is_left_behind() {
        let seen = Seen::new(&device(), Duration::from_secs(60));
        let acme = entry("acme", "t1");
        seen.run(&acme, "off");
        seen.said().await;

        seen.run(&acme, "on");
        tokio::time::sleep(LOOP_ENDS_WITHIN - Duration::from_secs(2)).await;
        assert_eq!(seen.said().await, [""; 0], "it waits");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(seen.said().await, ["t1 free", "acme up on"]);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(seen.said().await, ["acme down"], "it ended by itself");
        assert_eq!(seen.up("t1").0, 1);
    }

    /// The daemon's stop ends all of them inside its budget, a joined org's as
    /// one of the start's and one in the middle of a change, and starts none.
    #[tokio::test(start_paused = true)]
    async fn the_daemons_stop_ends_every_loop_and_begins_none() {
        let seen = Seen::new(&device(), Duration::from_secs(1));
        let (acme, other) = (entry("acme", "t1"), entry("other", "t2"));
        seen.run(&acme, "off");
        seen.run(&other, "off");
        seen.said().await;

        seen.run(&acme, "on");
        tokio::time::sleep(Duration::from_millis(500)).await;
        seen.shutdown.send_replace(true);
        assert!(!seen.run(&entry("late", "t3"), "off"), "the daemon stops");
        let mut tasks = seen.loops.close();
        let left = crate::runtime_exit::other_loops_end(&mut tasks, std::future::pending()).await;
        assert_eq!(left, 0);
        assert_eq!(seen.said().await, ["acme down", "other down"]);
        assert_eq!((seen.up("t1"), seen.up("t2")), ((0, 1), (0, 1)));
        assert!(!seen.run(&acme, "on"));
        assert!(!seen.loops.runs(&acme));
        assert!(seen.loops.close().is_empty());
    }

    /// Aborted, as by the end of the stop's budget: the loop goes with its task.
    #[tokio::test(start_paused = true)]
    async fn a_task_that_is_cut_off_takes_its_loop_along() {
        let seen = Seen::new(&device(), Duration::from_secs(60));
        seen.run(&entry("acme", "t1"), "off");
        seen.said().await;
        assert_eq!(seen.up("t1").0, 1);
        for task in seen.loops.close() {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        assert_eq!(seen.said().await, [""; 0], "it did not come to its end");
        assert_eq!(seen.up("t1").0, 0);
    }

    /// `org rm` and a join, with the daemon running: the enrollment comes back
    /// under another label, or the label under another enrollment. Neither
    /// leaves a loop of the entry that is gone.
    #[tokio::test(start_paused = true)]
    async fn an_entry_that_was_removed_leaves_no_loop_behind_a_join() {
        let seen = Seen::new(&device(), SOON);
        seen.run(&entry("acme", "t1"), "on");
        seen.said().await;

        seen.run(&entry("renamed", "t1"), "on");
        assert_eq!(seen.said().await, ["acme down", "t1 free", "renamed up on"]);
        assert_eq!(seen.up("t1"), (1, 1));

        seen.run(&entry("renamed", "t2"), "on");
        assert_eq!(
            seen.said().await,
            ["renamed down", "t1 free", "renamed up on"]
        );
        assert_eq!((seen.up("t1").0, seen.up("t2").0), (0, 1));
    }

    /// `org set-primary` on a running daemon puts the enrollment it runs as into
    /// `[[orgs]]`. That one has its loop.
    #[tokio::test(start_paused = true)]
    async fn the_enrollment_the_daemon_runs_as_gets_no_second_loop() {
        let seen = Seen::new(&device(), SOON);
        assert!(!seen.run(&entry("demoted", "t0"), "off"));
        assert_eq!(seen.said().await, [""; 0]);
    }
}
