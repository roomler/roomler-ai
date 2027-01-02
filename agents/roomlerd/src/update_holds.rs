// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5132 — the releases this device does not install now, and why, for a person's
//! process that cannot find out by itself.
//!
//! There are two: one that is installed while its `roomlerd.exe` waits
//! ([`crate::held_files`]), and one that failed here and is left alone
//! ([`crate::held_release`]). And while an install of ours is at work it installs
//! nothing else ([`installing`], #5379). On a per-Machine Windows install the desktop app and a
//! plain `self-update` run as the signed-in person. Windows refuses them the look at
//! the file, and the folder with the service's record. Both then read as "an update is
//! available", and the install a click started took the device offline for nothing. So
//! they ask the daemon ([`here`] answers `Request::UpdateHolds`), and what it says goes
//! into the check ([`Asker::Person`](crate::held_files::Asker)).

use crate::held_files::Waiting;
use crate::held_release::{Record, Store, beside, held};
use std::time::Duration;
use tokio::sync::Semaphore;
use tunnel_core::localapi::{Client, UpdateHold, UpdateHoldsInfo};

/// How long an asker of this daemon waits for its turn and its look together. Shorter
/// than the asker itself waits (2 s), so that it is told.
const LOOK_WITHIN: Duration = Duration::from_millis(1500);

/// What this daemon does not install now, read now: somebody waits for the answer, and
/// a file can have been let go since the last look. `None` where it could not be read in
/// time, or another program has the record open all that while.
pub(crate) async fn here() -> Option<UpdateHoldsInfo> {
    /// How often a record that is in use is tried, and the pause after each try.
    const TRIES: u32 = 8;
    const PAUSE: Duration = Duration::from_millis(50);
    static TURN: Semaphore = Semaphore::const_new(1);
    let look = || {
        let store = Store::here();
        let mut tries = 1;
        while store.is_in_use() {
            if tries == TRIES {
                tracing::warn!(
                    "another program has a held release's record open; the asker is told nothing"
                );
                return None;
            }
            tries += 1;
            std::thread::sleep(PAUSE);
        }
        let closed = store.machines_is_closed();
        let itself = crate::updater::updates_itself();
        let waiting = crate::held_files::waiting_here();
        let running = env!("CARGO_PKG_VERSION");
        let mut said = holds(running, itself, waiting, store.records(), closed);
        said.holds.extend(installing());
        Some(said)
    };
    #[cfg(test)]
    let look = tests::on_this_threads_device(look);
    one_at_a_time(&TURN, LOOK_WITHIN, look).await.flatten()
}

/// `look`, which reads the disk, on a thread of its own, and one at a time (`turn`):
/// however slow the disk is and however many ask, it costs this process one thread, and
/// never one that serves something else. `None` after `within`; a look that is still
/// going then keeps the turn until it ends.
async fn one_at_a_time<T: Send + 'static>(
    turn: &'static Semaphore,
    within: Duration,
    look: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let looked = async {
        let turn = turn.acquire().await.ok()?;
        let (tell, told) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("update-holds".into())
            .spawn(move || {
                let seen = look();
                drop(turn);
                let _ = tell.send(seen);
            })
            .ok()?;
        told.await.ok()
    };
    let seen = tokio::time::timeout(within, looked).await.ok().flatten();
    if seen.is_none() {
        tracing::warn!(
            ?within,
            "what holds an update could not be read in time; the asker is told nothing"
        );
    }
    seen
}

/// [`here`] for a device that runs `running`, and looks for updates by `itself` or not.
/// A record that is over with the release that waits is left out: that release is
/// installed. `closed`: the machine's record is not this account's to read.
fn holds(
    running: &str,
    itself: bool,
    waiting: Option<Waiting>,
    records: Vec<Record>,
    closed: bool,
) -> UpdateHoldsInfo {
    let records = beside(records, waiting.as_ref());
    let waits = waiting.map(|waiting| UpdateHold {
        why: waiting.sentence(running, itself),
        file: waiting.hold.code().into(),
        version: waiting.installed,
        state: UpdateHold::WAITS_FOR_RESTART.into(),
    });
    let back = records
        .iter()
        .filter(|record| held(std::slice::from_ref(record), &record.version, running).is_some())
        .map(|record| UpdateHold {
            version: record.version.clone(),
            state: UpdateHold::HELD_BACK.into(),
            why: record.sentence(),
            ..Default::default()
        });
    UpdateHoldsInfo {
        running: running.into(),
        holds: waits.into_iter().chain(back).collect(),
        closed,
    }
}

/// #5379 — the install of ours that is at work now, as a hold: until it is over nothing
/// else is installed. `None` where none is.
pub(crate) fn installing() -> Option<UpdateHold> {
    crate::post_install::our_install().map(|ours| UpdateHold {
        why: ours.sentence(),
        version: ours.version,
        state: UpdateHold::INSTALLING.into(),
        ..Default::default()
    })
}

/// What the running daemon says, asked once by a process that cannot tell itself: a
/// person's, without administrator rights, on a per-Machine install. `None` for every
/// other process, and where no daemon answers in time or it is older than the question.
///
/// ⚠️ An elevated process does not ask. It reads the machine's record and looks at the
/// file itself, and the daemon of an attended install is the signed-in person's: a
/// process that installs for the machine goes by nothing a person can change.
pub async fn ask_the_service() -> Option<UpdateHoldsInfo> {
    #[cfg(test)]
    if let Some(service) = tests::service_here() {
        return ask_over(async { Ok(service) }).await;
    }
    if !cannot_tell_itself() {
        return None;
    }
    ask_over(tunnel_core::localapi::connect()).await
}

/// Whether this process is one that asks.
#[cfg(target_os = "windows")]
fn cannot_tell_itself() -> bool {
    use crate::updater::{WindowsInstallFlavour, current_install_flavour};
    current_install_flavour() == WindowsInstallFlavour::PerMachine
        && !crate::win_identity::process_is_elevated()
}

/// Off Windows a person's process reads what the daemon does.
#[cfg(not(target_os = "windows"))]
fn cannot_tell_itself() -> bool {
    false
}

/// The question, over whatever `connects` to the daemon.
async fn ask_over(
    connects: impl Future<Output = std::io::Result<Client>>,
) -> Option<UpdateHoldsInfo> {
    const WITHIN: Duration = Duration::from_secs(2);
    let ask = async { connects.await?.update_holds().await };
    match tokio::time::timeout(WITHIN, ask).await {
        Ok(answer) => told(answer),
        Err(_) => told(Err(std::io::ErrorKind::TimedOut.into())),
    }
}

/// The answer, or `None` where the daemon gave none: the check goes on as before it.
fn told(answer: std::io::Result<UpdateHoldsInfo>) -> Option<UpdateHoldsInfo> {
    answer
        .inspect_err(|e| {
            tracing::info!(error = %e, "the service did not say whether it leaves a release alone");
        })
        .ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::held_files::{DeviceForTest, Hold};
    use crate::held_release::Cause;
    use crate::post_install::{AtWorkHere, OurInstall};
    use tunnel_core::localapi::{
        ClientPeer, FlowInfo, LocalApiState, NodeStatus, PeerInfo, Scope, serve_connection_scoped,
    };

    /// `look` on another thread, with this thread's device and records.
    pub(super) fn on_this_threads_device<T>(
        look: impl FnOnce() -> T + Send + 'static,
    ) -> impl FnOnce() -> T + Send + 'static {
        let (device, store) = (DeviceForTest::here(), Store::for_test());
        let at_work = AtWorkHere::seen();
        move || {
            DeviceForTest::set(device);
            Store::set_for_test(store);
            let _at_work = AtWorkHere::on(at_work);
            look()
        }
    }

    type Service = std::sync::Arc<dyn LocalApiState>;

    thread_local! {
        static SERVICE_HERE: std::cell::RefCell<Option<Service>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A client of `service` over the daemon's own dispatcher, as the pipe serves it.
    pub(crate) fn client_of(service: Service) -> Client {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            serve_connection_scoped(server, &*service, ClientPeer::UNKNOWN, Scope::Full).await
        });
        Client::over(client)
    }

    pub(super) fn service_here() -> Option<Client> {
        SERVICE_HERE.with(|s| s.borrow().clone()).map(client_of)
    }

    /// The device's service, for a person's process on this thread, until the guard drops.
    pub(crate) struct Asks;

    impl Asks {
        pub(crate) fn of(service: Service) -> Self {
            SERVICE_HERE.with(|s| *s.borrow_mut() = Some(service));
            Self
        }

        pub(crate) fn a_service_that_says(info: Option<UpdateHoldsInfo>) -> Self {
            Self::of(std::sync::Arc::new(Says(info)))
        }
    }

    /// This thread is on a device where `installed` is installed and its file is held,
    /// with the records in `folder`, until the guard drops.
    pub(crate) struct Here;

    impl Here {
        pub(crate) fn waits_for(installed: &str, store: Store) -> Self {
            DeviceForTest::set(Some(DeviceForTest {
                installed: installed.into(),
                hold: Hold::Held,
            }));
            Store::set_for_test(Some(store));
            Self
        }
    }

    impl Drop for Here {
        fn drop(&mut self) {
            DeviceForTest::set(None);
            Store::set_for_test(None);
        }
    }

    /// The installs of each of `releases` failed twice, says `store`.
    pub(crate) fn failed_twice(store: &Store, releases: &[&str]) {
        for version in releases {
            for started_unix in [100, 200] {
                store.failed(&crate::held_release::Failure {
                    version,
                    running: env!("CARGO_PKG_VERSION"),
                    started_unix,
                    why: "exit code 1603",
                });
            }
        }
    }

    impl Drop for Asks {
        fn drop(&mut self) {
            SERVICE_HERE.with(|s| *s.borrow_mut() = None);
        }
    }

    /// A service with this answer; with none it is one that does not know.
    struct Says(Option<UpdateHoldsInfo>);

    #[async_trait::async_trait]
    impl LocalApiState for Says {
        fn status(&self) -> NodeStatus {
            unreachable!("not asked")
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn update_holds(&self) -> Option<UpdateHoldsInfo> {
            self.0.clone()
        }
    }

    /// However many ask while the disk does not answer: one look, no thread that serves
    /// anything, and each asker is told in time that nothing is known. The next one after
    /// it gets its answer.
    #[tokio::test]
    async fn a_slow_look_keeps_one_thread_and_no_asker() {
        static TURN: Semaphore = Semaphore::const_new(1);
        const WITHIN: Duration = Duration::from_millis(200);
        let looks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (let_go, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Arc::new(std::sync::Mutex::new(held));
        let ask = |within| {
            let (looks, held) = (looks.clone(), held.clone());
            one_at_a_time(&TURN, within, move || {
                looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(6))
                    .is_ok()
            })
        };
        // This runtime has one thread, so a look on it would stop the clock as well.
        let began = std::time::Instant::now();
        let asks = futures::future::join_all((0..5).map(|_| ask(WITHIN)));
        assert_eq!(asks.await, vec![None; 5]);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 1);
        let_go.send(()).unwrap();
        let_go.send(()).unwrap();
        assert_eq!(ask(Duration::from_secs(10)).await, Some(true));
        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    fn record(version: &str, cause: Cause, tries: u32) -> Record {
        Record {
            version: version.into(),
            cause,
            tries,
            since_unix: 0,
            last_try_unix: 0,
            why: "a path of this device".into(),
        }
    }

    /// The daemon's own record is open in another program: it does not say that nothing is
    /// held back, nor that the record is closed to it. It says nothing, and once the
    /// record is let go, what it holds.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_record_in_use_is_no_answer() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().expect("a folder");
        let store = Store::at(dir.path());
        failed_twice(&store, &["99.0.2"]);
        let record = std::fs::read_dir(dir.path()).expect("the folder").next();
        let record = record.expect("a record").expect("a record").path();
        Store::set_for_test(Some(store));
        let open = || {
            let mut open = std::fs::OpenOptions::new();
            open.read(true).share_mode(0).open(&record).expect("open")
        };
        let holder = open();
        let said = here().await;
        drop(holder);
        assert!(said.is_none(), "{said:?}");
        // One that is let go meanwhile is read.
        let holder = open();
        let lets_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(holder);
        });
        let said = here().await;
        lets_go.join().expect("let go");
        Store::set_for_test(None);
        let said = said.expect("an answer");
        assert_eq!(said.holds[0].version, "99.0.2");
        assert!(!said.closed);
    }

    /// One answer for both: the installed release whose file waits, in every state of
    /// the file, and the one that failed here, in the sentence each is told with on the
    /// device itself. A release that failed once, or that the device has passed, is not
    /// left alone.
    #[test]
    fn the_answer_names_the_file_that_waits_and_the_release_held_back() {
        let failed = record("0.4.256", Cause::InstallFailed, 2);
        for hold in [Hold::Held, Hold::Free, Hold::Unknown] {
            let waiting = Waiting {
                installed: "0.4.255".into(),
                hold,
            };
            let said = waiting.sentence("0.4.254", true);
            let records = vec![failed.clone()];
            let info = holds("0.4.254", true, Some(waiting), records, false);
            assert_eq!(info.running, "0.4.254");
            let [waits, back] = &info.holds[..] else {
                panic!("{info:?}");
            };
            assert_eq!(waits.version, "0.4.255");
            assert_eq!((waits.file.as_str(), &waits.why), (hold.code(), &said));
            assert_eq!(waits.waits_for_restart(), hold != Hold::Free, "{hold:?}");
            assert_eq!((back.version.as_str(), back.file.as_str()), ("0.4.256", ""));
            assert_eq!(back.why, failed.sentence());
            assert!(!back.why.contains("a path of this device"));
            assert_eq!(info.of("0.4.256"), Some(back));
        }
        // A device that does not look for updates by itself is promised no check.
        let waiting = Waiting {
            installed: "0.4.255".into(),
            hold: Hold::Free,
        };
        let info = holds("0.4.254", false, Some(waiting), Vec::new(), false);
        assert!(!info.holds[0].why.contains("check"), "{info:?}");
        let rolled_back = vec![record("0.4.256", Cause::RolledBack, 0)];
        let info = holds("0.4.255", true, None, rolled_back, false);
        assert!(info.waiting().is_none() && info.of("0.4.256").is_some());
        for (running, tries) in [("0.4.254", 1), ("0.4.256", 2), ("0.4.257", 2)] {
            let records = vec![record("0.4.256", Cause::InstallFailed, tries)];
            let info = holds(running, true, None, records, false);
            assert_eq!(info.holds, [], "{running}");
        }
    }

    /// #5379 — while an install of ours is at work it holds every release, in a sentence
    /// of its own, beside what is held for good.
    #[tokio::test]
    async fn an_install_at_work_holds_every_release() {
        struct NoStore;
        impl Drop for NoStore {
            fn drop(&mut self) {
                Store::set_for_test(None);
            }
        }
        let dir = tempfile::tempdir().expect("a folder");
        let store = Store::at(dir.path());
        failed_twice(&store, &["99.0.2"]);
        let _no_store = NoStore;
        Store::set_for_test(Some(store));
        let said = here().await.expect("an answer");
        assert_eq!((said.installing(), said.of("99.0.3")), (None, None));

        let at_work = OurInstall {
            version: "99.0.1".into(),
            began_unix: 1_800_000_000,
        };
        let _at_work = AtWorkHere::on(Some(at_work.clone()));
        let said = here().await.expect("an answer");
        let hold = said.installing().expect("at work");
        assert_eq!(hold.version, "99.0.1");
        assert_eq!(hold.why, at_work.sentence());
        assert!(!hold.waits_for_restart());
        for release in ["99.0.1", "99.0.2", "99.0.3"] {
            assert_eq!(said.of(release), Some(hold), "{release}");
        }
        assert_eq!(said.holds.len(), 2, "{said:?}");
    }

    /// One release is never both: a record that is over with the release that waits is
    /// left out, so nothing says "held back" of a release that is installed. A record of
    /// a later release stays.
    #[test]
    fn a_release_that_waits_is_not_held_back_as_well() {
        let records = [
            record("0.4.257", Cause::InstallFailed, 2),
            record("0.4.256", Cause::InstallFailed, 2),
            record("0.4.255", Cause::RolledBack, 0),
        ];
        for hold in [Hold::Held, Hold::Free, Hold::Unknown] {
            let waiting = Waiting {
                installed: "0.4.256".into(),
                hold,
            };
            let info = holds("0.4.254", true, Some(waiting), records.to_vec(), false);
            let said: Vec<_> = info
                .holds
                .iter()
                .map(|hold| (hold.version.as_str(), hold.state.as_str()))
                .collect();
            let want = [
                ("0.4.256", UpdateHold::WAITS_FOR_RESTART),
                ("0.4.257", UpdateHold::HELD_BACK),
            ];
            assert_eq!(said, want, "{hold:?}");
            // Let go, it is an update to finish, and no old record hides that.
            assert_eq!(info.of("0.4.256").is_none(), hold == Hold::Free);
        }
    }

    /// The words are the ones that answer an update push, and the caps'.
    #[test]
    fn the_words_are_the_push_answers() {
        use roomler_ai_remote_control::models::{HeldFile, HeldRelease, UpdateWaitWord};
        assert_eq!(
            [UpdateHold::HELD, UpdateHold::FREE, UpdateHold::UNKNOWN],
            HeldFile::WORDS
        );
        assert_eq!(
            UpdateHold::WAITS_FOR_RESTART,
            UpdateWaitWord::WAITS_FOR_RESTART
        );
        assert_eq!(UpdateHold::HELD_BACK, HeldRelease::CODE);
    }

    /// A daemon older than the question answers that it does not know it: nothing is
    /// told, and the check goes on as before.
    #[test]
    fn an_older_daemon_tells_nothing() {
        let old = std::io::Error::other("localapi error: bad request: unknown variant");
        assert_eq!(told(Err(old)), None);
        let info = holds("0.4.255", true, None, Vec::new(), false);
        assert_eq!(told(Ok(info.clone())), Some(info));
    }
}
