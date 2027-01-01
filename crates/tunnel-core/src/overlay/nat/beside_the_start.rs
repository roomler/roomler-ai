// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5310 — the tests of a start on a Windows that is slow to undo what an earlier run's
//! router left, or never does.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::super::host_ledger::{self, HostLedger};
use super::owed_tests::alone;
use crate::start::{STAND_IN, StandIn, WAITS};

/// Windows' PowerShell. What takes a WinNAT instance out answers once it is let to, and
/// everything else at once.
#[derive(Clone, Default)]
pub(in crate::overlay) struct Windows {
    asked: Arc<Mutex<Vec<String>>>,
    answers: Arc<(Mutex<bool>, Condvar)>,
    code: Arc<AtomicU32>,
}

impl Windows {
    /// As [`Self::stand_in`], and what is asked first never answers, whatever it is.
    pub(in crate::overlay) fn stands_still(&self) -> StandIn {
        let it = self.clone();
        Arc::new(move |command| {
            it.asked.lock().unwrap().push(format!("{command:?}"));
            loop {
                std::thread::park();
            }
        })
    }

    pub(in crate::overlay) fn stand_in(&self) -> StandIn {
        let it = self.clone();
        Arc::new(move |command| {
            let args = command.get_args().map(|a| a.to_string_lossy());
            let line = args.collect::<Vec<_>>().join(" ");
            let takes_out = line.contains("Remove-NetNat");
            it.asked.lock().unwrap().push(line);
            let mut code = 0;
            if takes_out {
                let (answers, told) = &*it.answers;
                let waits = told.wait_while(answers.lock().unwrap(), |answers| !*answers);
                drop(waits.unwrap());
                code = it.code.load(Ordering::SeqCst);
            }
            use std::os::windows::process::ExitStatusExt as _;
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(code),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        })
    }

    /// It answers from here on, that first call too, and with `code`.
    pub(in crate::overlay) fn answers_with(&self, code: i32) {
        self.code
            .store(u32::try_from(code).unwrap(), Ordering::SeqCst);
        *self.answers.0.lock().unwrap() = true;
        self.answers.1.notify_all();
    }

    /// How often it was asked for `what`.
    pub(in crate::overlay) fn asked_for(&self, what: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|a| a.contains(what)).count()
    }

    /// All it was asked, in that order.
    pub(in crate::overlay) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// What a router of an earlier run left in the ledger, for its end was cut short.
pub(in crate::overlay) fn left_by_a_router() -> HostLedger {
    HostLedger {
        nat: vec!["roomler-overlay".into()],
        run: "1-1".into(),
        ..Default::default()
    }
}

/// A start beside `windows`, on a thread of its own: it may never return.
pub(in crate::overlay) fn start_beside(windows: &Windows) -> mpsc::Receiver<()> {
    let (goes_on, start) = mpsc::channel();
    let stand_in = windows.stand_in();
    std::thread::spawn(move || {
        WAITS.sync_scope(Duration::from_millis(1), || {
            STAND_IN.sync_scope(stand_in, || {
                host_ledger::purge_beside_the_start(&left_by_a_router());
            });
        });
        let _ = goes_on.send(());
    });
    start
}

pub(in crate::overlay) fn until(what: &str, there: impl Fn() -> bool) {
    let from = Instant::now();
    while !there() {
        assert!(from.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The start goes online behind this. Windows never answered here, and it is not waited
/// for. What the router left stays in the ledger until Windows has taken it out.
#[test]
fn a_start_goes_on_beside_a_removal_that_does_not_end() {
    let _alone = alone();
    let windows = Windows::default();
    let start = start_beside(&windows);
    let went_on = start.recv_timeout(Duration::from_secs(5));
    let asked = windows.asked_for("Remove-NetNat");
    let recorded = host_ledger::recorded_nat();
    windows.answers_with(0);
    went_on.expect("the device is offline for as long as Windows takes");
    assert!(asked <= 1, "{asked} PowerShells at once");
    assert_eq!(recorded, ["roomler-overlay"], "a crash now loses it");
    until("it is not taken out", || {
        host_ledger::recorded_nat().is_empty()
    });
    assert_eq!(windows.asked_for("Remove-NetNat"), 1);
}

/// Windows answers, and the instance is still there. The ledger keeps it, and it is
/// tried again.
#[test]
fn what_windows_did_not_take_out_stays_in_the_ledger() {
    let _alone = alone();
    let windows = Windows::default();
    windows.answers_with(3);
    let start = start_beside(&windows);
    let went_on = start.recv_timeout(Duration::from_secs(5));
    went_on.expect("the start waits");
    // On a thread of its own it has not begun yet.
    until("nothing was tried", || {
        windows.asked_for("Remove-NetNat") > 0
    });
    std::thread::sleep(Duration::from_millis(50));
    let recorded = host_ledger::recorded_nat();
    windows.answers_with(0);
    assert_eq!(recorded, ["roomler-overlay"], "Windows still has it");
    until("it is not tried again", || {
        host_ledger::recorded_nat().is_empty()
    });
    assert!(windows.asked_for("Remove-NetNat") > 1);
}
