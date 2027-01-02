// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the workers that this host has ended and Windows has not finished ending.
//!
//! A worker that is told to end is gone after a few hundredths of a second, and the next
//! one starts. On a busy computer it can stay for a minute and longer, with its network
//! adapter and its ports. The next worker starts all the same, as it always did, and it
//! is told of the one before it: its mesh waits until that one is gone, and the rest of
//! it does not (`tunnel_core::leaving`).
//!
//! The process is held here for as long, so that its id cannot become another program's.

#[cfg(feature = "system-context")]
use std::os::windows::io::BorrowedHandle;

#[cfg(feature = "system-context")]
use tunnel_core::leaving::{self, Leaving};

use super::*;

/// The ones that are not gone yet, the oldest first: it is the one with the adapter.
#[derive(Default)]
pub(super) struct Ended(Vec<(OwnedProcess, Instant)>);

impl Ended {
    /// `old` was terminated. Waits [`TERMINATE_WAIT`] at most for it to go, as every swap
    /// always did, and keeps it if it is not gone by then.
    pub(super) fn see_out(&mut self, old: OwnedProcess) {
        if old.wait_for_exit(TERMINATE_WAIT) {
            return;
        }
        tracing::warn!(
            pid = old.pid,
            wait_ms = TERMINATE_WAIT.as_millis() as u64,
            "supervisor: the ended worker is not gone yet; the mesh of a SYSTEM worker after \
             it waits until it is"
        );
        self.0.push((old, Instant::now()));
    }

    /// Let go of the ones that are gone.
    pub(super) fn look(&mut self) {
        self.0.retain(|(old, since)| {
            let gone = old.wait_for_exit(Duration::ZERO);
            if gone {
                tracing::info!(
                    pid = old.pid,
                    secs = since.elapsed().as_secs(),
                    "supervisor: the ended worker is gone"
                );
            }
            !gone
        });
    }

    /// The word for a SYSTEM worker that starts now. `None` with nobody to name, and then
    /// it is started exactly as always.
    #[cfg(feature = "system-context")]
    pub(super) fn word(&mut self) -> Option<String> {
        self.look();
        let one = |(old, _): &(OwnedProcess, Instant)| {
            // SAFETY: `old` owns the handle and outlives the borrow.
            let process = unsafe { BorrowedHandle::borrow_raw(old.process.raw()) };
            Some(Leaving {
                pid: old.pid,
                born: leaving::born(process)?,
            })
        };
        let all: Vec<Leaving> = self.0.iter().filter_map(one).collect();
        leaving::word(&all)
    }
}

/// This service's environment.
#[cfg(feature = "system-context")]
pub(super) fn own_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

/// `own`, this service's environment, with `word` in it: what a SYSTEM worker is started
/// with when there is one, in place of the plain copy it always had.
#[cfg(feature = "system-context")]
pub(super) fn env_with(
    own: impl IntoIterator<Item = (OsString, OsString)>,
    word: &str,
) -> Result<Vec<u16>> {
    let entry = |(name, value): (OsString, OsString)| -> Vec<u16> {
        let equals = std::iter::once(u16::from(b'='));
        let name = name.encode_wide().chain(equals);
        name.chain(value.encode_wide()).collect()
    };
    let own = own.into_iter().map(entry).collect();
    merge_env_block(own, &[(leaving::name().into(), word.into())])
}

/// The start of a SYSTEM worker: with `told`, the environment that names who is leaving,
/// and exactly as always where there is none. A start with it that is refused is followed
/// by the plain one in the same pass, because the worker must start
/// ([`tunnel_core::env::start_handing_on`] is the same rule for a person's worker). Its
/// mesh then asks for the adapter beside the old worker, as it always did.
///
/// Also whether the worker was told.
///
/// ⚠️ A program file that another program has open is no refusal: nothing was started, and
/// the next try says the word again.
#[cfg(feature = "system-context")]
pub(super) fn start_told<P>(
    told: Option<Result<Vec<u16>>>,
    start: impl Fn(Option<&[u16]>) -> Result<P>,
) -> Result<(P, bool)> {
    let Some(told) = told else {
        return Ok((start(None)?, false));
    };
    match told.and_then(|env| start(Some(&env))) {
        Ok(started) => Ok((started, true)),
        Err(e) if no_wait::comes_from_held(&e) => Err(e),
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "supervisor: the SYSTEM worker could not be started with the word about the \
                 ended one, so it is started without; its mesh does not wait for that one"
            );
            Ok((start(None)?, false))
        }
    }
}

#[cfg(all(test, feature = "system-context"))]
mod tests {
    use super::super::tests::{long_runner, own_token};
    use super::*;
    use std::os::windows::io::IntoRawHandle;

    /// A program that runs for half a minute, as a worker this host holds.
    fn worker() -> OwnedProcess {
        let child = long_runner();
        let pid = child.id();
        let process = std::os::windows::io::OwnedHandle::from(child).into_raw_handle();
        OwnedProcess::from_raw_parts(process, std::ptr::null_mut(), pid)
    }

    /// Nobody is leaving: no word, so the next worker is started as it always was.
    #[test]
    fn a_worker_that_is_gone_is_nobodys_word() {
        let mut ended = Ended::default();
        assert_eq!(ended.word(), None);
        let old = worker();
        old.terminate();
        ended.see_out(old);
        assert_eq!(ended.word(), None);
    }

    /// One that does not go is named by its id and its birth, until it is gone. Of three
    /// the two oldest are named.
    #[test]
    fn a_worker_that_does_not_go_is_named_until_it_is_gone() {
        let mut ended = Ended::default();
        let mut pids = Vec::new();
        for _ in 0..3 {
            let old = worker();
            pids.push(old.pid);
            ended.see_out(old);
        }
        let named = |word: Option<String>| -> Vec<u32> {
            let word = word.unwrap_or_default();
            let ones = word.split(',').filter(|one| !one.is_empty());
            ones.map(|one| {
                let (pid, born) = one.split_once(':').expect("an id and a birth");
                assert!(born.parse::<u64>().is_ok_and(|b| b > 0), "{one}");
                pid.parse().expect("an id")
            })
            .collect()
        };
        assert_eq!(named(ended.word()), pids[..2]);
        ended.0[0].0.terminate();
        assert!(ended.0[0].0.wait_for_exit(Duration::from_secs(10)));
        assert_eq!(named(ended.word()), pids[1..]);
        for (old, _) in &ended.0 {
            old.terminate();
            assert!(old.wait_for_exit(Duration::from_secs(10)));
        }
        assert_eq!(ended.word(), None);
        assert!(ended.0.is_empty(), "nothing of them is held any more");
    }

    /// The word is one variable more, and the rest is the environment as it was.
    #[test]
    fn the_word_is_one_variable_more() {
        let own = [
            ("=C:", r"C:\Windows\system32"),
            ("Path", r"C:\Windows"),
            ("Z", "a=b"),
        ];
        let block = env_with(own.map(|(n, v)| (n.into(), v.into())), "4711:1").unwrap();
        // SAFETY: a block `merge_env_block` built, so it is well formed.
        let entries = unsafe { env_entries(block.as_ptr()) };
        let entries: Vec<String> = entries
            .iter()
            .map(|e| String::from_utf16_lossy(e))
            .collect();
        assert_eq!(
            entries,
            [
                r"=C:=C:\Windows\system32",
                r"Path=C:\Windows",
                "ROOMLERD_LEAVING=4711:1",
                "Z=a=b",
            ]
        );
    }

    /// The word goes all the way: a program that is started as a SYSTEM worker is has it in
    /// its environment, and this service's own variables beside it.
    #[test]
    fn a_program_started_with_the_word_has_it_and_all_the_rest() {
        use crate::system_context::winlogon_token::{OwnedToken, spawn_system_in_session};
        let dir = tempfile::tempdir().unwrap();
        let says = dir.path().join("its-environment.txt");
        let more = [("ROOMLER_TEST_REST".into(), "kept".into())];
        let env = env_with(own_env().into_iter().chain(more), "4711:1").unwrap();
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let cmd = system.join("System32").join("cmd.exe");
        let set = format!("set>{}", says.display());
        let token = OwnedToken::new(own_token().into_raw()).unwrap();
        let until = Deadline::for_a_start();
        let child = spawn_system_in_session(&token, &cmd, &["/d", "/c", &set], Some(&env), until);
        let (process, thread, pid, _) = child.unwrap().into_raw_parts();
        let child = OwnedProcess::from_raw_parts(process, thread, pid);
        assert!(
            child.wait_for_exit(Duration::from_secs(60)),
            "it still runs"
        );
        let said = std::fs::read(&says).expect("what it says");
        let said = String::from_utf8_lossy(&said);
        // Only these: the rest of an environment is nobody's business in a log.
        let mut ours = Vec::from_iter(said.lines().filter(|line| {
            let name = line.split('=').next().unwrap_or_default();
            [leaving::name().as_str(), "ROOMLER_TEST_REST"].contains(&name)
        }));
        ours.sort_unstable();
        assert_eq!(ours, ["ROOMLERD_LEAVING=4711:1", "ROOMLER_TEST_REST=kept"]);
        let root = |line: &&str| line.to_lowercase().starts_with("systemroot=");
        let root = said.lines().find(root).expect("SystemRoot");
        assert!(root.ends_with(system.to_str().unwrap()), "{root}");
    }

    /// Windows refuses the start with the word: the plain one follows it, in the same pass.
    /// With nobody to name there is only the plain one, and no second. A start whose file
    /// another program has open is not over: the word is for the next try.
    #[test]
    fn a_refused_start_with_the_word_is_followed_by_the_plain_one() {
        use std::cell::RefCell;
        let starts = |told: Option<Result<Vec<u16>>>,
                      refused: fn(bool) -> Option<anyhow::Error>| {
            let seen = RefCell::new(Vec::new());
            let started = start_told(told, |env| {
                seen.borrow_mut().push(env.map(<[u16]>::to_vec));
                refused(env.is_some()).map_or(Ok("a worker"), Err)
            });
            let started = started.map_err(|e| format!("{e:#}"));
            (seen.into_inner(), started)
        };
        let env = || vec![0x41, 0, 0];
        let never = |_| None;
        let with_it = |with_it: bool| with_it.then(|| anyhow::anyhow!("err 87"));
        let both = |_| Some(anyhow::anyhow!("err 5"));
        let open = |_| Some(std::io::Error::from_raw_os_error(32).into());
        let (told, plain) = (|| Some(env()), || None);
        assert_eq!(
            starts(None, never),
            (vec![plain()], Ok(("a worker", false)))
        );
        assert_eq!(
            starts(Some(Ok(env())), never),
            (vec![told()], Ok(("a worker", true)))
        );
        assert_eq!(
            starts(Some(Ok(env())), with_it),
            (vec![told(), plain()], Ok(("a worker", false)))
        );
        let no_env = || Some(Err(anyhow::anyhow!("no environment")));
        assert_eq!(
            starts(no_env(), never),
            (vec![plain()], Ok(("a worker", false)))
        );
        assert_eq!(
            starts(Some(Ok(env())), both),
            (vec![told(), plain()], Err("err 5".into()))
        );
        let (seen, held) = starts(Some(Ok(env())), open);
        assert_eq!(seen, [told()]);
        assert!(held.is_err());
    }

    /// Only the SYSTEM arm asks for the word: what a signed-in person's worker needs is
    /// free only once the one before it is gone, so nothing changes for it. And only a
    /// worker on the service account believes it.
    #[test]
    fn only_the_system_worker_is_told() {
        let source = include_str!("../supervisor.rs");
        let asked: Vec<usize> = source.match_indices("ended.word()").map(|m| m.0).collect();
        assert_eq!(asked.len(), 1, "one start asks for the word");
        let arm = &source[..asked[0]];
        let arm = &arm[arm.rfind("(SpawnDecision::").expect("an arm")..];
        assert!(arm.starts_with("(SpawnDecision::SpawnSystemInSession(sid), true)"));
        // And every worker this host swaps out can be named.
        let swaps = source.matches("prior_end = Some(ENDED_BY_HOST);").count();
        assert_eq!(source.matches("ended.see_out(old.process);").count(), swaps);
        let main = include_str!("../../app.rs");
        assert_eq!(main.matches("leaving::take_word(").count(), 1);
        assert!(main.contains("leaving::take_word(on_the_service_account)"));
    }
}
