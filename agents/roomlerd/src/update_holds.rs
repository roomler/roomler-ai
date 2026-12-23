// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5132 — the releases this device does not install now, and why, for a person's
//! process that cannot find out by itself.
//!
//! There are two: one that is installed while its `roomlerd.exe` waits
//! ([`crate::held_files`]), and one that failed here and is left alone
//! ([`crate::held_release`]). On a per-Machine Windows install the desktop app and a
//! plain `self-update` run as the signed-in person. Windows refuses them the look at
//! the file, and the folder with the service's record. Both then read as "an update is
//! available", and the install a click started took the device offline for nothing. So
//! they ask the daemon ([`here`] answers `Request::UpdateHolds`), and what it says goes
//! into the check ([`Asker::Person`](crate::held_files::Asker)).

use crate::held_files::Waiting;
use crate::held_release::{Record, Store, held};
use tunnel_core::localapi::{UpdateHold, UpdateHoldsInfo};

/// What this daemon does not install now, read now: somebody waits for the answer, and
/// a file can have been let go since the last look.
pub(crate) fn here() -> UpdateHoldsInfo {
    holds(
        env!("CARGO_PKG_VERSION"),
        crate::held_files::waiting_here(),
        &Store::here().records(),
    )
}

/// [`here`] for a device that runs `running`.
fn holds(running: &str, waiting: Option<Waiting>, records: &[Record]) -> UpdateHoldsInfo {
    let waits = waiting.map(|waiting| UpdateHold {
        why: waiting.sentence(running),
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
    }
}

/// What the running daemon says, asked once by a process that cannot tell itself: a
/// person's, without administrator rights, on a per-Machine install. `None` for every
/// other process, and where no daemon answers in time or it is older than the question.
///
/// ⚠️ An elevated process does not ask. It reads the machine's record and looks at the
/// file itself, and the daemon of an attended install is the signed-in person's: a
/// process that installs for the machine goes by nothing a person can change.
#[cfg(target_os = "windows")]
pub async fn ask_the_service() -> Option<UpdateHoldsInfo> {
    use crate::updater::{WindowsInstallFlavour, current_install_flavour};
    const WITHIN: std::time::Duration = std::time::Duration::from_secs(2);
    if current_install_flavour() != WindowsInstallFlavour::PerMachine
        || crate::win_identity::process_is_elevated()
    {
        return None;
    }
    let ask = async { tunnel_core::localapi::connect().await?.update_holds().await };
    match tokio::time::timeout(WITHIN, ask).await {
        Ok(answer) => told(answer),
        Err(_) => told(Err(std::io::ErrorKind::TimedOut.into())),
    }
}

/// Off Windows a person's process reads what the daemon does.
#[cfg(not(target_os = "windows"))]
pub async fn ask_the_service() -> Option<UpdateHoldsInfo> {
    None
}

/// The answer, or `None` where the daemon gave none: the check goes on as before it.
#[cfg(any(target_os = "windows", test))]
fn told(answer: std::io::Result<UpdateHoldsInfo>) -> Option<UpdateHoldsInfo> {
    answer
        .inspect_err(|e| {
            tracing::info!(error = %e, "the service did not say whether it leaves a release alone");
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::held_files::Hold;
    use crate::held_release::Cause;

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
            let said = waiting.sentence("0.4.254");
            let info = holds("0.4.254", Some(waiting), std::slice::from_ref(&failed));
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
        let rolled_back = [record("0.4.256", Cause::RolledBack, 0)];
        let info = holds("0.4.255", None, &rolled_back);
        assert!(info.waiting().is_none() && info.of("0.4.256").is_some());
        for (running, tries) in [("0.4.254", 1), ("0.4.256", 2), ("0.4.257", 2)] {
            let records = [record("0.4.256", Cause::InstallFailed, tries)];
            assert_eq!(holds(running, None, &records).holds, [], "{running}");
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
        let info = holds("0.4.255", None, &[]);
        assert_eq!(told(Ok(info.clone())), Some(info));
    }
}
