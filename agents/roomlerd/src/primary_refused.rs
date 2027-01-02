// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5646 — the server refuses the primary enrollment, and the daemon stays for
//! the other organizations.
//!
//! A device's primary enrollment is the one in the config's own fields, and its
//! loop's end is the daemon's. So when the organization behind it removed the
//! device (`rc:goodbye` with `AgentDeleted` or `PolicyRejected`), the process
//! left with exit code 7, and the device went offline in every other
//! organization too: for good on Linux, whose units never restart a 7, and
//! again and again under the Windows service and launchd.
//!
//! Now the daemon leaves only when it serves nobody else:
//!
//! | At the goodbye | What happens |
//! |---|---|
//! | no loop of another organization runs | exit 7, as before |
//! | one runs, or is about to begin | [`Stay::out`]: what the primary held of the network ends, and its loop waits |
//! | later the last of them ends | exit 7, as before |
//! | the device is enrolled there again, or its quarantine is lifted | the loop dials again, in the same process |
//!
//! The primary keeps its place. Nothing here makes another organization the
//! primary: a quarantine can be lifted, and that place carries rights over the
//! whole computer (the self-update, adding organizations), which the person at
//! the device gives with `roomlerd org set-primary`.
//!
//! ⚠️ Nothing here calls `purge_exit_routes`. That is for a process that ends: it
//! takes out the DNS rules and the routes of every organization, and tells the
//! DNS side that the daemon stops. The primary's runtime reverts its own as it
//! ends (`overlay::end_org`).

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use roomler_ai_remote_control::signaling::AgentCloseReason;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use tunnel_core::localapi::OverlayView;

use crate::org_loops::OrgLoops;
use crate::remote_config::RemoteConfigServices;
use crate::service::Install;
use crate::token_renewal::{self, Enrollment, Reply};

/// How often the config file is looked at for a token the device was enrolled
/// again with. The supervisors that started a refused daemon again did it at
/// most this far apart.
const LOOKS_EVERY: Duration = Duration::from_secs(60);

/// Every so many looks the server is asked too, which is how a lifted quarantine
/// is heard of: five minutes.
const LOOKS_TO_AN_ASK: u32 = 5;

/// A server that cannot be asked (it has no renewal, or this device has it off)
/// is dialled instead, after so many asks: a quarter of an hour. The dial's own
/// goodbye is then the answer.
const ASKS_TO_A_DIAL: u32 = 3;

/// The primary's row in `roomler status`: why the server refuses it.
pub type Refusal = Arc<Mutex<Option<String>>>;

/// What the primary's loop needs to outlive a goodbye. `run_cmd` gives it to the
/// primary's context, and to no other.
#[derive(Clone)]
pub struct Stay {
    others: Arc<OrgLoops>,
    refusal: Refusal,
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    /// Worth a dial.
    Dial,
    /// The last loop of another organization has ended.
    NobodyLeft,
    /// The daemon stops.
    Stops,
}

/// What the server says about the device, asked without a control connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Accepts,
    Refuses,
    /// No such question on this server, or none from this device.
    CannotSay,
}

impl Stay {
    pub fn new(others: Arc<OrgLoops>, refusal: Refusal) -> Self {
        Self { others, refusal }
    }

    /// Whether the daemon serves another organization.
    pub fn is_needed(&self) -> bool {
        self.others.any_runs()
    }

    /// The server refused the primary enrollment for good, and its connection has
    /// ended with its sessions and its tunnels. Ends the rest of what is the
    /// primary's alone, says so where a person looks, and waits. `true`: the
    /// loop goes on, to dial or to stop. `false`: nobody is left to serve.
    pub async fn out(
        &self,
        primary: &Enrollment,
        ask_server: bool,
        remote_cfg: &RemoteConfigServices,
        (reason, message): (AgentCloseReason, &str),
        view: &watch::Sender<OverlayView>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> bool {
        // The uploads on this token stop, as at a 401 (#2512).
        primary.token.mark_refused(&primary.token.get());
        let status = status_line(reason, message);
        warn!(org = %primary.label, "{status}");
        *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
        let path = remote_cfg.config_path();
        let from = crate::signaling::re_enroll_from(path);
        let body = notice(reason, message, from, Install::detect(path));
        if let Err(e) = crate::notify::raise_attention_machine_aware_with_reason(
            crate::notify::REASON_GOODBYE,
            &body,
        ) {
            warn!(error = %e, "failed to write needs-attention sentinel for the refused primary");
        }

        tokio::select! {
            biased;
            () = stops(shutdown) => return true,
            () = end_network(&primary.tenant_id) => {}
        }
        // The address and the peers in it are gone with the runtime.
        view.send_replace(OverlayView::default());
        info!(org = %primary.label, "the refused organization's network is gone from this device");

        let then = self
            .wait(
                spread(),
                || enrolled_again(primary, remote_cfg),
                || ask(primary, ask_server),
                shutdown,
            )
            .await;
        if then == Then::Dial {
            *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) = None;
            info!(org = %primary.label, "asking the refused organization's server for a connection again");
        }
        then != Then::NobodyLeft
    }

    async fn wait<L: Future<Output = bool>, A: Future<Output = Answer>>(
        &self,
        (first_look, ahead): (Duration, u32),
        mut enrolled_again: impl FnMut() -> L,
        mut ask: impl FnMut() -> A,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Then {
        let worth_a_dial = async {
            let (mut looks, mut unanswered) = (ahead, 0u32);
            let mut until_next = first_look;
            loop {
                tokio::time::sleep(until_next).await;
                until_next = LOOKS_EVERY;
                if enrolled_again().await {
                    return;
                }
                looks += 1;
                if !looks.is_multiple_of(LOOKS_TO_AN_ASK) {
                    continue;
                }
                match ask().await {
                    Answer::Accepts => return,
                    Answer::Refuses => {}
                    Answer::CannotSay => unanswered += 1,
                }
                if unanswered == ASKS_TO_A_DIAL {
                    return;
                }
            }
        };
        let then = tokio::select! {
            biased;
            () = stops(shutdown) => Then::Stops,
            () = self.others.none_runs() => Then::NobodyLeft,
            () = worth_a_dial => Then::Dial,
        };
        // The daemon's stop ends the other loops too, and is no refusal.
        if *shutdown.borrow() {
            Then::Stops
        } else {
            then
        }
    }
}

/// An error is a daemon that is gone.
async fn stops(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

/// Only in a build with an overlay does an organization hold any network. What the
/// primary's server had this device relay for others goes first: only its server
/// can order that.
async fn end_network(_tenant: &str) {
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    {
        crate::relay_server::end_all();
        crate::overlay::end_org(_tenant).await;
    }
}

/// When the first look comes, and how many looks the first ask is ahead. An
/// organization that is archived refuses all its devices in one moment: they would
/// ask their server in one moment too, every time.
fn spread() -> (Duration, u32) {
    let first = rand::random_range(0..LOOKS_EVERY.as_millis() as u64);
    let ahead = rand::random_range(0..LOOKS_TO_AN_ASK);
    (Duration::from_millis(first), ahead)
}

/// The config file has another token for the same device: `roomlerd re-enroll`
/// wrote it. It is the one in use from here on.
async fn enrolled_again(primary: &Enrollment, remote_cfg: &RemoteConfigServices) -> bool {
    let stored = remote_cfg
        .stored_agent_token(&primary.server_url, &primary.tenant_id, &primary.agent_id)
        .await;
    let Some(stored) = stored.filter(|stored| *stored != primary.token.get()) else {
        return false;
    };
    crate::exec::register_secret(&stored);
    primary.token.set(stored);
    info!(org = %primary.label, "the device was enrolled again; using the new token in the config file");
    true
}

/// Whether the server would renew the token, which it does for no device it
/// refuses. The renewed token is let go: the one in use stays good until its own
/// end, and a loop that is refused again must not save one at every turn.
async fn ask(primary: &Enrollment, ask_server: bool) -> Answer {
    if !ask_server {
        return Answer::CannotSay;
    }
    match token_renewal::request(&primary.server_url, &primary.token.get()).await {
        Ok(Reply::Renewed { .. }) => Answer::Accepts,
        Ok(Reply::Refused { .. }) => Answer::Refuses,
        Ok(Reply::Unsupported) => Answer::CannotSay,
        Err(e) => {
            debug!(org = %primary.label, error = %format!("{e:#}"), "no answer about the refused device");
            Answer::Refuses
        }
    }
}

/// What `roomler status` says at the primary's row, and the log once. Its twin for
/// another organization is `signaling::SecondaryGoodbye`.
fn status_line(reason: AgentCloseReason, message: &str) -> String {
    format!(
        "server goodbye ({reason:?}): {message} — the primary organization refuses this machine \
         (removed, quarantined or refused by policy there). The daemon goes on for the other \
         organizations. Re-enroll it with `roomlerd re-enroll --token <new-jwt>`, or make another \
         one the primary with `roomlerd org set-primary <label>`"
    )
}

/// What the needs-attention file says, which the companion shows too. `from` is
/// `signaling::re_enroll_from`'s.
pub(crate) fn notice(
    reason: AgentCloseReason,
    message: &str,
    from: &str,
    install: Install,
) -> String {
    let why = crate::notify::goodbye_words(reason);
    let restart = match install {
        Install::LinuxSystem => "sudo systemctl restart roomlerd",
        _ => "roomler restart",
    };
    format!(
        "roomlerd: {why} in its primary organization.\n\n{message}\n\nThe other organizations of this \
         device are served as before. What belonged to the primary one has ended: its remote \
         sessions, its tunnels and its network.\n\nTo be in that organization again, re-enrol with a \
         fresh enrollment JWT from its admin UI{from}:\n\n\troomlerd re-enroll --token <new-jwt>\n\nThe \
         daemon takes the new token within a minute. After a lifted quarantine it connects by itself \
         within a few minutes.\n\nTo leave that organization, make another one the primary, remove \
         the old one and restart the daemon:\n\n\troomlerd org set-primary <label> --demoted-label \
         left\n\troomlerd org rm left\n\t{restart}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org_loops::test_support::{Seen, device, entry};
    use std::sync::atomic::{AtomicU32, Ordering};

    const MINUTE: Duration = Duration::from_secs(60);

    /// A device that looks after a whole minute and asks at the fifth look.
    const LAST: (Duration, u32) = (MINUTE, 0);

    struct Wait {
        seen: Seen,
        stay: Stay,
        asked: AtomicU32,
        spread: (Duration, u32),
    }

    impl Wait {
        /// A daemon whose other organization `acme` runs.
        async fn new() -> Self {
            let seen = Seen::new(&device(), Duration::from_millis(200));
            seen.run(&entry("acme", "t1"), "off");
            seen.said().await;
            let stay = Stay::new(seen.loops.clone(), Default::default());
            assert!(stay.is_needed());
            Self {
                seen,
                stay,
                asked: AtomicU32::new(0),
                spread: LAST,
            }
        }

        /// How the wait ends and how long it took, with a server that says
        /// `answer(n)` to the n-th ask, and a file that never changes.
        async fn ends(&self, answer: impl Fn(u32) -> Answer) -> (Then, Duration) {
            let begun = tokio::time::Instant::now();
            let ask = || {
                let said = answer(self.asked.fetch_add(1, Ordering::SeqCst) + 1);
                async move { said }
            };
            let mut shutdown = self.seen.shutdown.subscribe();
            let look = || async { false };
            let then = self.stay.wait(self.spread, look, ask, &mut shutdown);
            let then = then.await;
            (then, Duration::from_secs(begun.elapsed().as_secs()))
        }
    }

    /// The bug itself, at its smallest: while somebody else is served, the refusal
    /// of the primary is no end. It is one when the last of them is refused too.
    #[tokio::test(start_paused = true)]
    async fn the_daemon_leaves_only_when_nobody_is_left() {
        let wait = Wait::new().await;
        wait.seen.run(&entry("other", "t2"), "off");
        wait.seen.said().await;
        let refusals = async {
            tokio::time::sleep(MINUTE * 60).await;
            wait.seen.refuse("t1");
            tokio::time::sleep(MINUTE * 60).await;
            assert!(wait.stay.is_needed(), "the second one is served");
            wait.seen.refuse("t2");
        };
        let ((then, took), ()) = tokio::join!(wait.ends(|_| Answer::Refuses), refusals);
        assert_eq!(then, Then::NobodyLeft);
        assert_eq!(took, MINUTE * 120);
        assert!(!wait.stay.is_needed());
        // Every five minutes, and not more often.
        let asked = wait.asked.load(Ordering::SeqCst);
        assert!((23..=24).contains(&asked), "asked {asked} times");
    }

    /// A change of the other organization's mode ends its loop and begins the next:
    /// in between it is served all the same.
    #[tokio::test(start_paused = true)]
    async fn a_loop_that_is_replaced_is_somebody_left() {
        let wait = Wait::new().await;
        let change = async {
            tokio::time::sleep(MINUTE).await;
            wait.seen.run(&entry("acme", "t1"), "on");
            assert!(wait.stay.is_needed(), "one is owed from the order on");
            tokio::time::sleep(MINUTE * 2).await;
            assert_eq!(wait.seen.up("t1"), (1, 1));
        };
        let (ended, ()) = tokio::join!(wait.ends(|_| Answer::Accepts), change);
        assert_eq!(ended, (Then::Dial, MINUTE * 5), "the first ask's answer");
    }

    /// A lifted quarantine is heard of by asking, and a server that cannot be asked
    /// is dialled, a quarter of an hour apart.
    #[tokio::test(start_paused = true)]
    async fn the_server_is_asked_again_and_dialled_when_it_cannot_say() {
        let wait = Wait::new().await;
        let ended = wait.ends(|n| match n {
            1..4 => Answer::Refuses,
            _ => Answer::Accepts,
        });
        assert_eq!(ended.await, (Then::Dial, MINUTE * 20));

        let wait = Wait::new().await;
        let ended = wait.ends(|_| Answer::CannotSay).await;
        assert_eq!(ended, (Then::Dial, MINUTE * 15));
    }

    /// Devices that were refused in one moment do not ask in one moment. Each asks no
    /// more often than every five minutes, wherever it begins.
    #[tokio::test(start_paused = true)]
    async fn many_refused_devices_do_not_ask_at_once() {
        let second = Duration::from_secs(1);
        for (spread, first) in [
            (LAST, MINUTE * 5),
            ((second * 20, 4), second * 20),
            ((second * 40, 2), MINUTE * 2 + second * 40),
        ] {
            let mut wait = Wait::new().await;
            wait.spread = spread;
            let ended = wait.ends(|_| Answer::Accepts).await;
            assert_eq!(ended, (Then::Dial, first), "{spread:?}");

            let mut wait = Wait::new().await;
            wait.spread = spread;
            let ended = wait.ends(|n| match n {
                1 => Answer::Refuses,
                _ => Answer::Accepts,
            });
            let second_ask = (Then::Dial, first + MINUTE * 5);
            assert_eq!(ended.await, second_ask, "{spread:?}");
        }
        let all: Vec<_> = (0..200).map(|_| spread()).collect();
        assert!(
            all.iter()
                .all(|(first, ahead)| *first < MINUTE && *ahead < 5)
        );
        assert!((0..5).all(|n| all.iter().any(|(_, ahead)| *ahead == n)));
    }

    /// A token the device was enrolled again with is taken at the next look, with
    /// the server asked nothing.
    #[tokio::test(start_paused = true)]
    async fn a_new_enrollment_is_taken_within_a_minute() {
        let wait = Wait::new().await;
        let begun = tokio::time::Instant::now();
        let looks = AtomicU32::new(0);
        let look = || {
            let there = looks.fetch_add(1, Ordering::SeqCst) == 2;
            async move { there }
        };
        let ask = || {
            wait.asked.fetch_add(1, Ordering::SeqCst);
            async { Answer::Refuses }
        };
        let mut shutdown = wait.seen.shutdown.subscribe();
        let then = wait.stay.wait(LAST, look, ask, &mut shutdown).await;
        assert_eq!(then, Then::Dial);
        assert_eq!(begun.elapsed().as_secs(), 180);
        assert_eq!(wait.asked.load(Ordering::SeqCst), 0);
    }

    /// The daemon's stop ends the other loops as well, and that is no reason to leave
    /// with 7: a stop that reads as a removal is not started again on Linux.
    #[tokio::test(start_paused = true)]
    async fn a_stop_is_a_stop() {
        let wait = Wait::new().await;
        let stop = async {
            tokio::time::sleep(MINUTE).await;
            wait.seen.shutdown.send_replace(true);
            wait.seen.said().await;
        };
        let (ended, ()) = tokio::join!(wait.ends(|_| Answer::Refuses), stop);
        assert_eq!(ended, (Then::Stops, MINUTE));

        // The goodbye came as the daemon was stopping, with the others over already.
        assert!(!wait.stay.is_needed());
        let ended = wait.ends(|_| Answer::Refuses).await;
        assert_eq!(ended, (Then::Stops, Duration::ZERO));
    }

    /// What a person reads names what goes on, both ways out, and the restart of the
    /// install it is on.
    #[test]
    fn the_words_name_what_goes_on_and_the_ways_out() {
        let reason = AgentCloseReason::AgentDeleted;
        let text = notice(reason, "Removed.", "", Install::LinuxSystem);
        for said in [
            "roomlerd: the server removed or quarantined this device in its primary organization.",
            "\n\nRemoved.\n\n",
            "other organizations of this device are served as before",
            "\troomlerd re-enroll --token <new-jwt>",
            "\troomlerd org set-primary <label> --demoted-label left\n\troomlerd org rm left\n",
            "\tsudo systemctl restart roomlerd",
        ] {
            assert!(text.contains(said), "{said:?} is not in\n{text}");
        }
        assert!(!text.contains("will not reconnect"), "{text}");
        let text = notice(reason, "Removed.", "", Install::WindowsService);
        assert!(text.ends_with("\troomler restart"), "{text}");
        let status = status_line(reason, "Removed.");
        for said in ["Removed.", "re-enroll --token", "org set-primary <label>"] {
            assert!(status.contains(said), "{status}");
        }
    }
}
