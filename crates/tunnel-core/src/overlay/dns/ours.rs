// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5223 — which DNS rules of ours Windows has stored, asked before a
//! `powershell` is started to remove them.
//!
//! Every start and every exit of the daemon ran one to remove the exit node's
//! catch-all rule, 1.3 to 2.6 s on two PCs in use, and nearly always there was
//! none. Each MagicDNS zone ran one more as the runtime was let go, 3.7 to
//! 4.7 s after the clean stop: past the runtime's budget, so the exit waited
//! 3 s for it and then left it behind (#2718's line).
//!
//! - **Windows' own store is read first** ([`judge`]). Where it holds nothing
//!   of ours, nothing is started. Any doubt is the `powershell` of before: a
//!   rule we cannot read, a form we do not know, a change of ours still running.
//! - **Ours is what carries one of our comments**, and nothing else is removed:
//!   another program's rule may be for the same namespace.
//! - **Once a stop has begun, a zone's end runs nothing** ([`Changes`]). The
//!   exit's one `powershell` removes the zones' rules with the catch-all.
//!
//! Only a rule's removal needs `powershell`; nothing here writes.

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// The comment of the exit node's catch-all rule. Also the selector of a
/// (re)steer's clear, which must leave the zones' rules alone.
pub(super) const EXIT_DNS_NRPT_TAG: &str = "roomler-exit-dns";

/// The comment of a MagicDNS zone's rule. One written before #5223 has none: its
/// own daemon removes it, or the next setup of that zone, both by its namespace.
pub(super) const ZONE_NRPT_TAG: &str = "roomler-magic-dns";

/// A stored rule's comment, or why it could not be read as one.
pub(in crate::overlay) type Comment = Result<Option<String>, String>;
/// Every rule of one store, or why the store was not read whole.
pub(in crate::overlay) type Store = Result<Vec<Comment>, String>;

/// What a purge has to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Left {
    /// Every stored rule was read, and none is ours.
    Nothing,
    /// Rules of our MagicDNS zones alone. They send only the overlay's own names
    /// to a resolver that is gone, and the next start sets them again.
    Zones,
    /// The exit node's catch-all: every name of this PC goes to it.
    CatchAll,
    /// Why the look does not say.
    Unsure(String),
}

/// What `stores` hold of ours. By the cmdlets' own comparison, which does not
/// tell upper from lower case.
pub(super) fn judge(stores: &[Store]) -> Left {
    let (mut unsure, mut zone) = (None, false);
    for store in stores {
        let rules = match store {
            Ok(rules) => rules,
            Err(why) => {
                unsure = Some(why.clone());
                continue;
            }
        };
        for comment in rules {
            match comment {
                Ok(Some(c)) if c.eq_ignore_ascii_case(EXIT_DNS_NRPT_TAG) => return Left::CatchAll,
                Ok(Some(c)) => zone |= c.eq_ignore_ascii_case(ZONE_NRPT_TAG),
                Ok(None) => {}
                Err(why) => unsure = Some(why.clone()),
            }
        }
    }
    match unsure {
        Some(why) => Left::Unsure(why),
        None if zone => Left::Zones,
        None => Left::Nothing,
    }
}

impl Left {
    /// How long a start, or an exit a replacement follows, waits for the purge:
    /// `bound` at most, and not at all for the zones' rules alone. `None` where
    /// there is nothing to remove, and no purge starts.
    pub(super) fn wait(&self, bound: Duration) -> Option<Duration> {
        match self {
            Left::Nothing => None,
            Left::Zones => Some(Duration::ZERO),
            Left::CatchAll | Left::Unsure(_) => Some(bound),
        }
    }
}

/// The purge's script: the rules with one of our comments.
pub(super) fn purge_script() -> String {
    format!(
        "Get-DnsClientNrptRule | Where-Object {{ $_.Comment -eq '{EXIT_DNS_NRPT_TAG}' -or \
         $_.Comment -eq '{ZONE_NRPT_TAG}' }} | \
         Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue"
    )
}

/// What this process does to the rules, for the purge at its end.
pub(super) struct Changes(Mutex<State>);

struct State {
    /// The process ends: no change starts any more.
    stopping: bool,
    /// Changes whose program runs now. A look says nothing about what they add.
    running: usize,
}

/// This process's.
pub(super) static CHANGES: Changes = Changes::new();

/// A change of the rules, for as long as its program runs.
pub(super) struct Running(&'static Changes);

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.running = state.running.saturating_sub(1);
    }
}

impl Changes {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(State {
            stopping: false,
            running: 0,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold this while a program changes the rules. `None` once the process
    /// ends: what it adds would outlive the process, and what it removes the
    /// exit's purge removes.
    pub(super) fn begin(&'static self) -> Option<Running> {
        let mut state = self.state();
        if state.stopping {
            return None;
        }
        state.running += 1;
        Some(Running(self))
    }

    /// The process ends. Whether this is the first word of it. Never undone: every
    /// caller ends the process.
    pub(super) fn stop(&self) -> bool {
        !std::mem::replace(&mut self.state().stopping, true)
    }

    /// Whether the process ends.
    pub(super) fn stopping(&self) -> bool {
        self.state().stopping
    }

    /// What is left of ours by `stores`.
    ///
    /// #5236 — it does not say what a program of the start before may still add. The
    /// look of this start sees to that once the program has ended, and at a stop a
    /// purge that waits for it (`dns::purge_behind_running_changes`).
    pub(super) fn left(&self, stores: impl FnOnce() -> Vec<Store>) -> Left {
        let running = self.state().running;
        match running {
            0 => judge(&stores()),
            n => Left::Unsure(format!("{n} DNS change(s) of ours still run")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(comment: &str) -> Comment {
        Ok(Some(comment.to_string()))
    }

    fn refused<T>() -> Result<T, String> {
        Err("refused".to_string())
    }

    /// None stored, or another program's alone: a VPN's with a comment of its own
    /// or with none, and one that only begins like ours.
    #[test]
    fn a_store_with_nothing_of_ours_needs_no_purge() {
        let theirs = vec![
            Ok(None),
            rule(""),
            rule("roomler-exit-dns of the vpn"),
            rule("vpn"),
        ];
        for stores in [
            vec![],
            vec![Ok(vec![])],
            vec![Ok(vec![]), Ok(theirs.clone())],
            vec![Ok(theirs), Ok(vec![])],
        ] {
            assert_eq!(judge(&stores), Left::Nothing, "{stores:?}");
        }
    }

    #[test]
    fn a_rule_of_ours_is_found_beside_others() {
        for (comment, left) in [
            (EXIT_DNS_NRPT_TAG, Left::CatchAll),
            ("Roomler-Exit-DNS", Left::CatchAll),
            (ZONE_NRPT_TAG, Left::Zones),
            ("Roomler-Magic-DNS", Left::Zones),
        ] {
            let stores = [Ok(vec![rule("vpn"), rule(comment), Ok(None)])];
            assert_eq!(judge(&stores), left, "{comment}");
        }
        let both = [Ok(vec![rule(ZONE_NRPT_TAG), rule(EXIT_DNS_NRPT_TAG)])];
        assert_eq!(judge(&both), Left::CatchAll);
    }

    /// A store that does not open, a rule that does not, a comment that is not
    /// text. What could be read says nothing about the rest.
    #[test]
    fn what_cannot_be_read_is_a_doubt() {
        for stores in [
            vec![refused()],
            vec![refused(), Ok(vec![])],
            vec![Ok(vec![Ok(None)]), refused()],
            vec![Ok(vec![refused(), Ok(None)])],
            vec![Ok(vec![rule(ZONE_NRPT_TAG), refused()])],
        ] {
            let left = judge(&stores);
            assert!(matches!(left, Left::Unsure(_)), "{stores:?}: {left:?}");
        }
        // Ours beside it is ours all the same.
        let stores = [Ok(vec![refused(), rule(EXIT_DNS_NRPT_TAG)])];
        assert_eq!(judge(&stores), Left::CatchAll);
    }

    /// Only what sends every name to a dead resolver, or may, is waited for.
    #[test]
    fn a_purge_starts_only_for_a_rule_and_is_waited_for_only_where_it_matters() {
        let bound = Duration::from_secs(5);
        for (left, wait) in [
            (Left::Nothing, None),
            (Left::Zones, Some(Duration::ZERO)),
            (Left::CatchAll, Some(bound)),
            (Left::Unsure("refused".into()), Some(bound)),
        ] {
            assert_eq!(left.wait(bound), wait, "{left:?}");
        }
    }

    /// By our comments and nothing else: never by a namespace, which another
    /// program's rule can have too.
    #[test]
    fn the_purge_removes_by_our_comments_alone() {
        assert_eq!(
            purge_script(),
            "Get-DnsClientNrptRule | Where-Object { $_.Comment -eq 'roomler-exit-dns' -or \
             $_.Comment -eq 'roomler-magic-dns' } | \
             Remove-DnsClientNrptRule -Force -ErrorAction SilentlyContinue"
        );
    }

    /// A stop comes while a rule is being added.
    #[test]
    fn a_stop_lets_no_change_begin_and_a_running_one_is_a_doubt() {
        static CHANGES: Changes = Changes::new();
        let stored = || vec![Ok(vec![rule(ZONE_NRPT_TAG)])];
        drop(CHANGES.begin().expect("no stop yet"));
        assert_eq!(CHANGES.left(stored), Left::Zones, "that one has ended");
        let adding = CHANGES.begin().expect("no stop yet");

        assert!(!CHANGES.stopping());
        assert!(CHANGES.stop(), "the first word of it");
        assert!(!CHANGES.stop(), "and only the first");
        assert!(CHANGES.stopping());
        assert!(CHANGES.begin().is_none(), "the exit's purge has it now");
        let left = CHANGES.left(|| panic!("a rule may come yet: nothing to look at"));
        assert!(matches!(left, Left::Unsure(_)), "{left:?}");
        drop(adding);
        assert_eq!(CHANGES.left(stored), Left::Zones);
    }
}
