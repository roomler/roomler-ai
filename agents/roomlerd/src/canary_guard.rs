// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D23 — the crash guard of `rc_media_canary`.
//!
//! An `rc_media_canary` entry turns a media path's new code on before its
//! field proof, in a SYSTEM or root process, and since D23 a server push can
//! add one. A path that takes the daemon down with it (a GPU path can take
//! the OS down with it) must not run again at every restart, on a device that
//! then keeps leaving the fleet. So:
//!
//! 1. **Before** a session runs an entry beyond the build's default, the
//!    session's record is written whole beside the config file, and its
//!    rename flushed, so an OS crash cannot take it back
//!    ([`CanaryGuard::open`], `supervision::Durable::Name`). If it cannot be
//!    written or flushed, the session runs no canary entry at all
//!    (`<path>:unguarded`): a crash under it would leave nothing to hold it
//!    by.
//! 2. The session's paths carry its [`CanaryMark`]
//!    (`media_paths::MediaPaths::with_mark`), and the peer, the pump and the
//!    capture stage each hold a clone. The record goes [`RELEASE_GRACE`] after
//!    the LAST of them drops (review F6), so a crash while the session's media
//!    code winds down still holds. A clean stop clears every record, only
//!    where no media code can still run (review F5): after the runtime shut
//!    down within its budget ([`CanaryGuard::finish_clean_stop`], which the
//!    graceful door asks for), and just before a deliberate exit
//!    (`run_end::mark_deliberate_end`).
//! 3. A record still there when the daemon starts ([`CanaryGuard::start`])
//!    HOLDS its entries: every session refuses each (`<path>:crashed`) until
//!    `rc_media_canary` stops naming it, and the config report says so
//!    (`ConfigReport::held`).
//!
//! ⚠️ **Conservative on purpose, and unlike #3289's crash count**: a record
//! left by a run its host ended, or by an OS restart (a bugcheck, a power
//! loss, a hard reset), holds as a crash does. A GPU path can take the OS
//! down with it, so "the OS restarted" is no alibi here; a false hold costs
//! one `ADMINISTRATOR` re-add, a false clear a crash loop on a fleet device
//! (the hub's ruling on D23, 2026-12-15).
//!
//! ⚠️ **Held, not deleted from the config file**: the standing desired config
//! is sent again at every reconnect and would write the entry straight back.
//! A held entry lifts only when the list stops naming it; naming it again is
//! a new add, which the server asks `ADMINISTRATOR` for. An entry stays held
//! while the device's own list names it OR the last push that carried the key
//! named it ([`CanaryGuard::note_push`]): a local edit lifts only an entry no
//! push names, or the standing push would write a lifted entry back with no
//! new add (review F4); and an entry only the device's own list names lifts
//! only when that list stops naming it, whatever a push named (review 2 P1:
//! a device whose opt-in was revoked after a push, or whose key went back to
//! not managed, still holds a crash under its own entry). One false hold
//! follows, on the safe side: a removal and a re-add the device never saw
//! (it was offline in between) leave the entry held; with the device online,
//! a removal push lifts it, and the `ADMINISTRATOR`'s add then runs it.
//!
//! The record lives beside the config, in the one folder every install
//! flavour lets the daemon write; in the Windows machine folder it is written
//! by handle (FR-145, `supervision::write_whole_in`). A process that runs on a
//! view of a person's file (a one-row Mac's screen worker, FR-43 P3a) writes
//! nothing and keeps no guard: it runs only its own file's entries, as before
//! D23, since the root daemon hands it no canary entry.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::media_paths::{Entries, MediaPath, Refusal};
use crate::supervision::Durable;

/// The guard's record, beside the config file the daemon runs from.
pub const RECORD_FILE: &str = "rc-media-canary.json";

/// How long a session's record outlives the last holder of its paths.
///
/// The session's paths travel with its media code (the peer, the pump, the
/// capture stage: review F6), but not into everything that code builds: an
/// encoder, a capture or a GPU context is released as ITS owner drops, on
/// whichever thread holds it, and the pump is aborted and never awaited
/// (`AgentPeer::stop_serving`). A crash in that teardown (a GPU path's
/// release) is a crash under the entry, so the record stays this long after
/// the last holder drops: a floor, not the whole wait. An unclean end inside
/// the grace holds the entry, as any unclean end does (the hub's ruling (a));
/// a clean stop inside it clears the record, as any clean stop does. Zero in
/// this crate's unit tests, which read a release at once;
/// `a_record_outlives_its_peer_by_the_grace` reads the grace itself.
pub const RELEASE_GRACE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(30)
};

/// The record: the sessions running canary entries now, the entries held,
/// and the list the pushes name.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    #[serde(default)]
    open: Vec<Open>,
    #[serde(default)]
    held: Vec<Held>,
    /// The names, sorted, of the last push that carried `rc_media_canary`
    /// (blank and `none` name nothing); `None` while no push has. A held
    /// entry a push named lifts only when a push stops naming it: the
    /// standing request is sent again at every reconnect, so a local edit
    /// that lifted it would be undone by the next push, and the entry would
    /// run again with no new add (#4991, review F4). A push that does not
    /// carry the key leaves this as it is: an older pod relays the frame
    /// without the key during a roll, and the server's "not managed" names
    /// nothing either way. So once a push named an entry, only a push lifts
    /// its hold. An entry this list does not name is the device's own list's
    /// to lift (review 2 P1). A record that could not be read or parsed is
    /// seeded with the local list's names here (review 2 P3): the
    /// conservative reading, in which only a push lifts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pushed: Option<Vec<String>>,
}

/// One session that runs canary entries, written before it runs them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Open {
    /// The session, hex.
    session: String,
    /// This run's mark for it: a re-offer builds a new peer for the same
    /// session, and the displaced peer must release only its own record.
    mark: u64,
    /// The entries beyond the build's default that the session runs.
    entries: Vec<String>,
    pid: u32,
    /// Unix ms the record was written.
    at_ms: u64,
    /// The agent that ran them.
    version: String,
}

/// An entry held: a session ran it, and the daemon did not survive it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Held {
    pub entry: String,
    /// The session it ran in, hex.
    pub session: String,
    /// Unix ms that session's record was written.
    pub at_ms: u64,
    /// The agent that ran it.
    pub version: String,
}

/// The daemon's one guard, cloned into every org loop with the remote-config
/// services that read it at each session's open.
#[derive(Clone)]
pub struct CanaryGuard {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    path: PathBuf,
    /// The machine's `%PROGRAMDATA%` when the record is in the machine
    /// folder (Windows), for the write by handle.
    machine: Option<PathBuf>,
    record: Record,
    next_mark: u64,
    /// [`RELEASE_GRACE`], or a test's own.
    grace: Duration,
    /// The graceful door was taken ([`CanaryGuard::ask_clean_stop`]).
    stop_asked: bool,
}

/// A session's record, carried by the session's paths (one `Arc` shared by
/// every clone): dropping the last releases the record [`RELEASE_GRACE`]
/// later.
pub struct CanaryMark {
    guard: CanaryGuard,
    mark: u64,
    /// The guard's grace, copied at the open (review 2 P2): the drop runs
    /// wherever the last holder drops (the signalling loop's task, an aborted
    /// pump's poll) and must not wait on the guard's lock, which a write
    /// holds across its fsync.
    grace: Duration,
}

impl Drop for CanaryMark {
    fn drop(&mut self) {
        let grace = self.grace;
        if grace.is_zero() {
            self.guard.release(self.mark);
            return;
        }
        // A thread of its own: the drop runs where the last holder of the
        // session's paths drops them (the signalling loop's task, the pump's,
        // the capture stage's thread), none of which may wait out the grace.
        let (guard, mark) = (self.guard.clone(), self.mark);
        let scheduled = std::thread::Builder::new()
            .name("rc-canary-release".into())
            .spawn(move || {
                std::thread::sleep(grace);
                guard.release(mark);
            });
        if let Err(e) = scheduled {
            // The conservative way round: the record stays until a clean
            // stop, and an unclean end before that holds its entries.
            tracing::warn!(
                mark, error = %e,
                "FR-167 D23: the rc_media_canary guard could not schedule a session's release; \
                 its record stays until a clean stop"
            );
        }
    }
}

impl std::fmt::Debug for CanaryMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanaryMark")
            .field("mark", &self.mark)
            .finish()
    }
}

/// Where the guard's record is kept for a daemon running from `config_path`.
pub fn record_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name(RECORD_FILE)
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The names a list holds, known to this build or not, by equality.
fn named(canary: &Entries) -> impl Iterator<Item = &str> {
    canary
        .paths
        .iter()
        .map(|p| p.wire())
        .chain(canary.unknown.iter().map(String::as_str))
}

/// The names a list holds, sorted and once each: [`Record::pushed`]'s form.
fn sorted_names(canary: &Entries) -> Vec<String> {
    let mut names: Vec<String> = named(canary).map(str::to_string).collect();
    names.sort();
    names.dedup();
    names
}

impl CanaryGuard {
    /// The start's guard, for a daemon running from `config_path` whose
    /// `rc_media_canary` reads `canary` now. Every session the record still
    /// holds open did not end before this run: its entries are held, each
    /// with a WARN. A held entry nothing names any more is lifted
    /// (`Inner::lift_unnamed`: neither `canary` nor the last push that
    /// carried the key names it).
    ///
    /// A record that cannot be read or parsed tells nothing about the last
    /// run, so every entry `canary` names is held, as after a crash, and
    /// counts as pushed, so only a push lifts it (review 2 P3): the
    /// conservative reading. Written back at once when anything changed; a
    /// write that fails is said, and the next session's write tries again.
    pub fn start(config_path: &Path, canary: Option<&str>) -> Self {
        let path = record_path(config_path);
        let machine = crate::supervision::machine_base_of(&path);
        Self::start_in(path, machine, canary)
    }

    /// [`Self::start`] with the record at `path`, below `machine` when that is
    /// the machine folder's base.
    pub(crate) fn start_in(path: PathBuf, machine: Option<PathBuf>, canary: Option<&str>) -> Self {
        let mut inner = Inner {
            path,
            machine,
            record: Record::default(),
            next_mark: 1,
            grace: RELEASE_GRACE,
            stop_asked: false,
        };
        let names = crate::media_paths::parse(canary);
        let before = match std::fs::read(&inner.path) {
            Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
                Ok(record) => Some(record),
                Err(e) => {
                    tracing::warn!(
                        path = %inner.path.display(), error = %e,
                        "FR-167 D23: the rc_media_canary guard's record does not parse; \
                         holding every entry the list names, as after a crash"
                    );
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Record::default()),
            Err(e) => {
                tracing::warn!(
                    path = %inner.path.display(), error = %e,
                    "FR-167 D23: the rc_media_canary guard's record cannot be read; \
                     holding every entry the list names, as after a crash"
                );
                None
            }
        };
        let changed = match before {
            Some(record) => {
                let had = record.clone();
                inner.record = record;
                inner.hold_leftovers();
                inner.record != had
            }
            None => {
                // What a push named is lost with the record, so every name the
                // list holds counts as pushed (review 2 P3): only a push lifts
                // these holds, never a local edit the standing push might undo.
                inner.record.pushed = Some(sorted_names(&names));
                // What a session could have run: the list's paths beyond the
                // build's default (a name this build does not know runs
                // nothing, and a default runs anyway).
                let at_ms = unix_ms();
                for path in names.paths.iter().filter(|p| !p.new_by_default()) {
                    inner.hold(Held {
                        entry: path.wire().to_string(),
                        session: String::new(),
                        at_ms,
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    });
                }
                true
            }
        };
        let lifted = inner.lift_unnamed(&names);
        if changed || lifted {
            inner.save_or_say("the start");
        }
        for held in &inner.record.held {
            tracing::warn!(
                entry = %held.entry,
                session = %held.session,
                version = %held.version,
                "FR-167 D23: rc_media_canary entry HELD — the daemon did not survive a session \
                 that ran it; every session refuses it ({}:crashed) until rc_media_canary stops \
                 naming it",
                held.entry
            );
        }
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// This guard, and every clone of it, with a release grace of its own:
    /// the tests of the grace, here and in the integration harness, which
    /// cannot wait out [`RELEASE_GRACE`]'s 30 s (review F10). Production never
    /// calls it (`no_production_code_sets_a_grace`).
    #[doc(hidden)]
    pub fn with_release_grace(self, grace: Duration) -> Self {
        self.lock().grace = grace;
        self
    }

    /// The entries of `canary` this guard holds, each refused
    /// [`Refusal::Crashed`]; a held entry nothing names any more is lifted
    /// first (and the record written).
    pub fn withheld(&self, canary: &Entries) -> Vec<(MediaPath, Refusal)> {
        let mut inner = self.lock();
        if inner.lift_unnamed(canary) {
            inner.save_or_say("a lift");
        }
        canary
            .paths
            .iter()
            .filter(|p| inner.record.held.iter().any(|h| h.entry == p.wire()))
            .map(|p| (*p, Refusal::Crashed))
            .collect()
    }

    /// FR-167 D33 (R10b, the #5029 review's n2) — [`Self::withheld`], read
    /// without waiting and without writing: no lift, no save, and `None`
    /// while another thread holds the record (a session's open or release,
    /// across its write's flush). For the hello's arm of `cell_table`, which is
    /// rendered on an org's control loop (`Announcer::caps`), where a wait on a
    /// flush is what review 2's P2 kept out.
    pub fn held_now(&self, canary: &Entries) -> Option<Vec<(MediaPath, Refusal)>> {
        let inner = match self.inner.try_lock() {
            Ok(inner) => inner,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(
            canary
                .paths
                .iter()
                .filter(|p| inner.record.held.iter().any(|h| h.entry == p.wire()))
                .map(|p| (*p, Refusal::Crashed))
                .collect(),
        )
    }

    /// A push carried `rc_media_canary` as `value` (past the push's gates,
    /// applied or found already in the file): the guard remembers the names
    /// it holds, and lifts each held entry it no longer names (a kill push).
    /// Written with the name flushed when anything changed: losing this write
    /// to an OS crash would give a local edit back the lift of an entry the
    /// standing push still names.
    pub fn note_push(&self, value: &str) {
        let pushed = crate::media_paths::parse(Some(value));
        let names = sorted_names(&pushed);
        let mut inner = self.lock();
        let changed = inner.record.pushed.as_ref() != Some(&names);
        inner.record.pushed = Some(names);
        // The file was just written to the pushed list (or already held it),
        // so it is the local list too (review 2 P1).
        let lifted = inner.lift_unnamed(&pushed);
        if changed || lifted {
            let record = inner.record.clone();
            if let Err(e) = inner.write(&record, Durable::Name) {
                tracing::warn!(
                    path = %inner.path.display(), error = %e,
                    "FR-167 D23: the rc_media_canary guard's record was not written at a push"
                );
            }
        }
    }

    /// The held entries, `<entry>:crashed`, for the config report
    /// (`ConfigReport::held`), after the lift `canary` (the list the file
    /// holds now) allows.
    pub fn held_named(&self, canary: Option<&str>) -> Vec<String> {
        let names = crate::media_paths::parse(canary);
        let mut inner = self.lock();
        if inner.lift_unnamed(&names) {
            inner.save_or_say("a lift");
        }
        inner
            .record
            .held
            .iter()
            .map(|h| format!("{}:crashed", h.entry))
            .collect()
    }

    /// Before a session runs `entries` (canary entries beyond the build's
    /// default): its record, written whole, with the rename flushed before
    /// this returns. `Err` when it could not be written or flushed, and the
    /// session must then run none of them. The mark releases the record when
    /// dropped.
    pub fn open(
        &self,
        session_id: bson::oid::ObjectId,
        entries: &[MediaPath],
    ) -> Result<CanaryMark, String> {
        let mut inner = self.lock();
        let mark = inner.next_mark;
        inner.next_mark += 1;
        let mut next = inner.record.clone();
        next.open.push(Open {
            session: session_id.to_hex(),
            mark,
            entries: entries.iter().map(|p| p.wire().to_string()).collect(),
            pid: std::process::id(),
            at_ms: unix_ms(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        });
        // The name flushed too (review F1): the session runs the entry only
        // once an OS crash can no longer take the record back.
        inner.write(&next, Durable::Name)?;
        inner.record = next;
        let grace = inner.grace;
        drop(inner);
        Ok(CanaryMark {
            guard: self.clone(),
            mark,
            grace,
        })
    }

    /// The session behind `mark` ended: its record goes. A write that fails
    /// leaves it in the file, where a later crash holds its entries: the
    /// conservative way round.
    fn release(&self, mark: u64) {
        let mut inner = self.lock();
        let before = inner.record.open.len();
        inner.record.open.retain(|o| o.mark != mark);
        if inner.record.open.len() != before {
            inner.save_or_say("a session's end");
        }
    }

    /// A clean stop: every session's record goes, and what is held stays.
    /// Called where the process is about to end with no session's media code
    /// left running: after the runtime has shut down within its budget
    /// ([`Self::finish_clean_stop`]), and just before a deliberate exit
    /// (`run_end::mark_deliberate_end`).
    pub fn clean_stop(&self) {
        let mut inner = self.lock();
        if !inner.record.open.is_empty() {
            inner.record.open.clear();
            inner.save_or_say("a clean stop");
        }
    }

    /// The graceful door was taken (review F5): a stop that has been asked
    /// for is not yet a clean stop, since the sessions' media code winds down
    /// after it, so this clears nothing. [`Self::finish_clean_stop`] does,
    /// once the runtime is gone.
    pub fn ask_clean_stop(&self) {
        self.lock().stop_asked = true;
    }

    /// After the daemon's runtime has shut down: a stop the graceful door
    /// asked for clears the sessions' records when the runtime ended within
    /// its budget (`runtime_ended`). A blocking task left behind may still be
    /// running a session's media code, so the records then stay, and an
    /// unclean end before the exit holds their entries. `None` when there was
    /// nothing to decide (no stop asked, or no session's record open),
    /// `Some(true)` when it cleared, `Some(false)` when it kept them.
    pub fn finish_clean_stop(&self, runtime_ended: bool) -> Option<bool> {
        let mut inner = self.lock();
        if !inner.stop_asked || inner.record.open.is_empty() {
            return None;
        }
        if !runtime_ended {
            return Some(false);
        }
        inner.record.open.clear();
        inner.save_or_say("a clean stop");
        Some(true)
    }

    /// The sessions' records, as the file should hold them (tests).
    #[cfg(test)]
    fn open_sessions(&self) -> Vec<String> {
        self.lock()
            .record
            .open
            .iter()
            .map(|o| o.session.clone())
            .collect()
    }
}

impl Inner {
    /// Every session still open in the record did not end before this run:
    /// its entries are held.
    fn hold_leftovers(&mut self) {
        let open = std::mem::take(&mut self.record.open);
        for session in open {
            for entry in session.entries {
                self.hold(Held {
                    entry,
                    session: session.session.clone(),
                    at_ms: session.at_ms,
                    version: session.version.clone(),
                });
            }
        }
    }

    /// Hold `held`, once per entry: an entry held already keeps its first
    /// session.
    fn hold(&mut self, held: Held) {
        if !self.record.held.iter().any(|h| h.entry == held.entry) {
            self.record.held.push(held);
        }
    }

    /// Lift each held entry nothing names any more; `true` when one went.
    /// An entry stays held while `local`, the list the file holds, names it,
    /// or while the last push that carried the key ([`Record::pushed`])
    /// names it. So a pushed entry lifts only when a push stops naming it (a
    /// local edit cannot lift what the standing push would write back), and
    /// an entry only the device's own list names lifts only when that list
    /// stops naming it (review 2 P1: a push that carried the key once never
    /// turns a local entry's hold into no hold).
    fn lift_unnamed(&mut self, local: &Entries) -> bool {
        let before = self.record.held.len();
        let pushed = self.record.pushed.take();
        self.record.held.retain(|h| {
            let by_push = pushed
                .as_ref()
                .is_some_and(|names| names.contains(&h.entry));
            let keep = by_push || named(local).any(|n| n == h.entry);
            if !keep {
                tracing::info!(
                    entry = %h.entry,
                    pushed = pushed.is_some(),
                    "FR-167 D23: rc_media_canary no longer names a held entry, in the device's \
                     list or in the last push that carried the key; the hold is lifted (naming it \
                     again is a new add)"
                );
            }
            keep
        });
        self.record.pushed = pushed;
        self.record.held.len() != before
    }

    /// Write `record` whole. `durable` is [`Durable::Name`] for a session's
    /// open alone: an OS crash that took back any other write leaves an older
    /// record, which holds more, never less (a release lost is a false hold).
    fn write(&self, record: &Record, durable: Durable) -> Result<(), String> {
        let body =
            serde_json::to_vec(record).map_err(|e| format!("encoding the canary record: {e}"))?;
        crate::supervision::write_whole_in(
            self.machine.as_deref(),
            &self.path,
            &body,
            "rc_media_canary guard record",
            durable,
        )
    }

    fn save_or_say(&self, what: &str) {
        if let Err(e) = self.write(&self.record, Durable::Bytes) {
            tracing::warn!(
                path = %self.path.display(), error = %e,
                "FR-167 D23: the rc_media_canary guard's record was not written at {what}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_paths::MediaPath::*;

    fn guard_in(dir: &Path, canary: Option<&str>) -> CanaryGuard {
        CanaryGuard::start_in(dir.join(RECORD_FILE), None, canary)
    }

    fn entries(list: &str) -> Entries {
        crate::media_paths::parse(Some(list))
    }

    fn on_disk(dir: &Path) -> Record {
        serde_json::from_slice(&std::fs::read(dir.join(RECORD_FILE)).unwrap()).unwrap()
    }

    /// A crash mid-session holds its entries at the next start, whatever
    /// ended the run: the record left behind is all the guard asks. Every
    /// session then refuses the entry `crashed`, and the report names it.
    #[test]
    fn a_crash_mid_session_holds_the_entry_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let list = "capture_wait,copy_readback";
        let guard = guard_in(dir.path(), Some(list));
        let session = bson::oid::ObjectId::new();
        let mark = guard.open(session, &[CaptureWait]).unwrap();
        assert_eq!(
            on_disk(dir.path()).open.len(),
            1,
            "written before the session runs"
        );
        // The crash: the process goes, its mark is never dropped.
        std::mem::forget(mark);

        let next = guard_in(dir.path(), Some(list));
        assert_eq!(
            next.withheld(&entries(list)),
            vec![(CaptureWait, Refusal::Crashed)]
        );
        assert_eq!(next.held_named(Some(list)), vec!["capture_wait:crashed"]);
        let record = on_disk(dir.path());
        assert!(record.open.is_empty(), "{record:?}");
        assert_eq!(record.held[0].session, session.to_hex());
        // And it stays held across a start after that one.
        let third = guard_in(dir.path(), Some(list));
        assert_eq!(
            third.withheld(&entries(list)),
            vec![(CaptureWait, Refusal::Crashed)]
        );
    }

    /// FR-167 D33 (R10b, n2) — the hello's read of the guard holds what
    /// `withheld` holds, writes nothing, and answers `None` rather than wait
    /// while the record is held.
    #[test]
    fn the_hello_s_read_holds_what_a_session_s_does_and_never_waits() {
        let dir = tempfile::tempdir().unwrap();
        let list = "encode_stage,cell_table";
        let guard = guard_in(dir.path(), Some(list));
        assert_eq!(guard.held_now(&entries(list)), Some(vec![]));
        let mark = guard
            .open(bson::oid::ObjectId::new(), &[CellTable])
            .unwrap();
        std::mem::forget(mark);

        let next = guard_in(dir.path(), Some(list));
        let before = std::fs::read(dir.path().join(RECORD_FILE)).unwrap();
        assert_eq!(
            next.held_now(&entries(list)),
            Some(vec![(CellTable, Refusal::Crashed)])
        );
        assert_eq!(
            next.held_now(&entries(list)),
            Some(next.withheld(&entries(list)))
        );
        assert_eq!(
            std::fs::read(dir.path().join(RECORD_FILE)).unwrap(),
            before,
            "the read wrote nothing"
        );
        let busy = next.lock();
        assert_eq!(next.held_now(&entries(list)), None, "never a wait");
        drop(busy);
    }

    /// The hub's ruling (a), the start's half: the guard reads no boot id and
    /// no host's word, so a record left behind holds whatever ended the run,
    /// an unclean OS restart included, and only a session's end or a clean
    /// stop clears it. That the record outlives an OS crash at all is the
    /// write's half: `open_returns_only_after_the_record_s_name_is_flushed`
    /// here, and AC5's forced bugcheck in the field.
    #[test]
    fn the_start_reads_no_boot_id_and_no_host_s_word() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        std::mem::forget(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .unwrap(),
        );
        // A reboot leaves the same file a crash does; the start reads only it.
        drop(guard);
        let after_reboot = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(
            after_reboot.held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"]
        );
    }

    /// A session's end and a clean stop clear the record: the next start
    /// holds nothing.
    #[test]
    fn a_session_end_or_a_clean_stop_clears_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        let ended = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        drop(ended);
        assert!(on_disk(dir.path()).open.is_empty());

        // Two live at the clean stop.
        let a = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        let b = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        guard.clean_stop();
        assert!(on_disk(dir.path()).open.is_empty());
        // The peers drop after the stop: nothing to release, nothing breaks.
        drop((a, b));
        let next = guard_in(dir.path(), Some("capture_wait"));
        assert!(next.withheld(&entries("capture_wait")).is_empty());
        assert!(next.held_named(Some("capture_wait")).is_empty());
    }

    /// Review F10: the grace builder is the tests' alone. No source file of
    /// the daemon but this one names it, so production runs [`RELEASE_GRACE`].
    #[test]
    fn no_production_code_sets_a_grace() {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|x| x == "rs")
                    && std::fs::read_to_string(&path)
                        .unwrap_or_default()
                        .contains("with_release_grace")
                {
                    found.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        walk(&src, &mut found);
        assert_eq!(found, vec![src.join("canary_guard.rs")]);
    }

    /// Review F5: the graceful door only ASKS for the clean stop, since the
    /// sessions' media code winds down as the runtime goes. The records go
    /// once the runtime has shut down within its budget, and stay when a
    /// blocking task was left behind, so the next start holds their entries.
    #[test]
    fn a_graceful_stop_clears_only_once_the_runtime_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        let live = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        // No stop was asked: the runtime's end alone clears nothing.
        assert_eq!(guard.finish_clean_stop(true), None);
        assert_eq!(on_disk(dir.path()).open.len(), 1);

        guard.ask_clean_stop();
        assert_eq!(on_disk(dir.path()).open.len(), 1, "asked is not cleared");
        // A blocking task outlived the budget: the record stays.
        assert_eq!(guard.finish_clean_stop(false), Some(false));
        assert_eq!(on_disk(dir.path()).open.len(), 1);
        let left = tempfile::tempdir().unwrap();
        std::fs::copy(dir.path().join(RECORD_FILE), left.path().join(RECORD_FILE)).unwrap();
        assert_eq!(
            guard_in(left.path(), Some("capture_wait")).held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"],
            "an exit with the task left behind holds the entry"
        );
        // Within the budget: cleared.
        assert_eq!(guard.finish_clean_stop(true), Some(true));
        assert!(on_disk(dir.path()).open.is_empty());
        assert_eq!(guard.finish_clean_stop(true), None, "nothing left to clear");
        drop(live);
        assert!(
            guard_in(dir.path(), Some("capture_wait"))
                .held_named(Some("capture_wait"))
                .is_empty()
        );
    }

    /// The record outlives its session's peer by the grace: an unclean end
    /// while the session's media code winds down still holds the entry, and
    /// after the grace the record goes. A clean stop inside the grace clears
    /// it at once.
    #[test]
    fn a_record_outlives_its_peer_by_the_grace() {
        let grace = std::time::Duration::from_millis(400);
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait")).with_release_grace(grace);
        let dropped_at = std::time::Instant::now();
        drop(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .unwrap(),
        );
        // Inside the grace: a crash now leaves the record, and the next start
        // holds the entry.
        let crashed = tempfile::tempdir().unwrap();
        std::fs::copy(
            dir.path().join(RECORD_FILE),
            crashed.path().join(RECORD_FILE),
        )
        .unwrap();
        if dropped_at.elapsed() < grace {
            assert_eq!(
                guard_in(crashed.path(), Some("capture_wait")).held_named(Some("capture_wait")),
                vec!["capture_wait:crashed"]
            );
        }
        // After it, the record is gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !on_disk(dir.path()).open.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "released after the grace"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(dropped_at.elapsed() >= grace, "never before the grace");

        // A clean stop inside the grace clears the record at once, and the
        // late release then finds nothing to write.
        let guard = guard_in(dir.path(), Some("capture_wait"))
            .with_release_grace(std::time::Duration::from_secs(3600));
        drop(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .unwrap(),
        );
        assert_eq!(on_disk(dir.path()).open.len(), 1);
        guard.clean_stop();
        assert!(on_disk(dir.path()).open.is_empty());
    }

    /// A re-offer builds a new peer for the same session: the displaced
    /// peer's drop releases its own record, never the new one's.
    #[test]
    fn a_displaced_peer_releases_only_its_own_record() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        let session = bson::oid::ObjectId::new();
        let old = guard.open(session, &[CaptureWait]).unwrap();
        let new = guard.open(session, &[CaptureWait]).unwrap();
        drop(old);
        assert_eq!(guard.open_sessions(), vec![session.to_hex()]);
        assert_eq!(on_disk(dir.path()).open.len(), 1);
        drop(new);
        assert!(on_disk(dir.path()).open.is_empty());
    }

    /// The hold lifts when the list stops naming the entry, and only then:
    /// `none`, a blank, a shorter list. Here no push has carried the key, so
    /// the device's own list decides (`a_hold_a_push_named_lifts_only_by_a_push`
    /// reads the other case). Naming it again later runs it.
    #[test]
    fn the_hold_lifts_when_the_list_stops_naming_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait,copy_readback"));
        std::mem::forget(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait, CopyReadback])
                .unwrap(),
        );
        for kill in [Some("copy_readback"), Some("none"), Some(""), None] {
            let dir2 = tempfile::tempdir().unwrap();
            std::fs::copy(dir.path().join(RECORD_FILE), dir2.path().join(RECORD_FILE)).unwrap();
            let next = guard_in(dir2.path(), Some("capture_wait,copy_readback"));
            assert_eq!(next.held_named(Some("capture_wait,copy_readback")).len(), 2);
            let still = next.held_named(kill);
            assert!(
                !still.contains(&"capture_wait:crashed".to_string()),
                "{kill:?}: {still:?}"
            );
            assert!(
                next.withheld(&entries("capture_wait")).is_empty(),
                "{kill:?}"
            );
            assert!(
                on_disk(dir2.path())
                    .held
                    .iter()
                    .all(|h| h.entry != "capture_wait")
            );
        }
        // A list that still names it keeps it held, in any spelling.
        let next = guard_in(dir.path(), Some(" copy_readback , capture_wait "));
        assert_eq!(
            next.held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"]
        );
    }

    /// Review F4: once a push has named an entry, only a push lifts its
    /// hold. A local edit lifts no entry a push still names (the standing
    /// push would write it back at the next reconnect and run it with no new
    /// add); a push that stops naming it lifts it; a push naming it again
    /// runs it. The pushed list survives a restart, in the record.
    #[test]
    fn a_hold_a_push_named_lifts_only_by_a_push() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        guard.note_push("capture_wait");
        std::mem::forget(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .unwrap(),
        );
        let next = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(
            on_disk(dir.path()).pushed,
            Some(vec!["capture_wait".into()])
        );
        // The owner's local `none`, then a session on it: nothing runs, and
        // the hold stays.
        assert!(next.withheld(&entries("none")).is_empty());
        assert_eq!(next.held_named(Some("none")), vec!["capture_wait:crashed"]);
        // The standing push writes the entry back: still held.
        next.note_push(" capture_wait ");
        assert_eq!(
            next.withheld(&entries("capture_wait")),
            vec![(CaptureWait, Refusal::Crashed)]
        );
        // A restart keeps both.
        let next = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(next.held_named(Some("")), vec!["capture_wait:crashed"]);
        // The kill push lifts it; a later push naming it is the new add.
        next.note_push("none");
        assert!(next.held_named(Some("none")).is_empty());
        next.note_push("capture_wait");
        assert!(next.withheld(&entries("capture_wait")).is_empty());
        assert_eq!(
            on_disk(dir.path()).pushed,
            Some(vec!["capture_wait".into()])
        );

        // An entry no push ever named still lifts by a local edit.
        let local = tempfile::tempdir().unwrap();
        let guard = guard_in(local.path(), Some("copy_readback"));
        std::mem::forget(
            guard
                .open(bson::oid::ObjectId::new(), &[CopyReadback])
                .unwrap(),
        );
        let next = guard_in(local.path(), Some("copy_readback"));
        assert_eq!(next.held_named(Some("copy_readback")).len(), 1);
        assert!(next.held_named(Some("none")).is_empty());
    }

    /// Review 2 P1: a push that once carried the key does not decide an entry
    /// it never named. A device whose opt-in was revoked after a push (gate 4
    /// refuses every later one), or whose key went back to not managed, runs
    /// an entry of its own list: a crash under it holds across every restart,
    /// and only the device's own list lifts it.
    #[test]
    fn a_hold_only_the_local_list_names_lifts_only_by_the_local_list() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), None);
        // A push carried the key and named nothing.
        guard.note_push("none");
        assert_eq!(on_disk(dir.path()).pushed, Some(vec![]));
        // Then the device's own list names capture_wait, and the daemon dies
        // under a session that ran it.
        assert!(guard.withheld(&entries("capture_wait")).is_empty());
        std::mem::forget(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .unwrap(),
        );
        let next = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(
            next.withheld(&entries("capture_wait")),
            vec![(CaptureWait, Refusal::Crashed)],
            "held at the start, and at the session's open"
        );
        assert_eq!(
            next.held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"]
        );
        // And across a restart after that one, with the pushed list kept.
        let third = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(
            third.withheld(&entries("capture_wait")),
            vec![(CaptureWait, Refusal::Crashed)]
        );
        assert_eq!(on_disk(dir.path()).pushed, Some(vec![]));
        // The device's own `none` lifts it; naming it again is a new add.
        assert!(third.held_named(Some("none")).is_empty());
        assert!(on_disk(dir.path()).held.is_empty());
        assert!(third.withheld(&entries("capture_wait")).is_empty());
    }

    /// A record that does not parse tells nothing about the last run: every
    /// entry the list names is held, and the file is written fresh. What a
    /// push named went with it, so the list's names count as pushed (review 2
    /// P3): a local edit lifts none of them, and a push that stops naming one
    /// does.
    #[test]
    fn an_unreadable_record_holds_what_the_list_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RECORD_FILE), b"{ not json").unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        assert_eq!(
            guard.held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"]
        );
        assert_eq!(on_disk(dir.path()).held.len(), 1);
        assert_eq!(
            on_disk(dir.path()).pushed,
            Some(vec!["capture_wait".into()])
        );
        // A local `none` lifts nothing; a restart keeps the hold.
        assert_eq!(guard.held_named(Some("none")), vec!["capture_wait:crashed"]);
        let next = guard_in(dir.path(), None);
        assert_eq!(
            next.held_named(Some("capture_wait")),
            vec!["capture_wait:crashed"]
        );
        // The kill push lifts it.
        next.note_push("none");
        assert!(next.held_named(Some("capture_wait")).is_empty());
        assert!(on_disk(dir.path()).held.is_empty());
    }

    /// Review 2 P2: a mark's drop takes no lock. It runs wherever the last
    /// holder of the session's paths drops them (the signalling loop's task,
    /// an aborted pump's poll), and a write holds the guard's lock across
    /// its fsync: the grace was copied at the open.
    #[test]
    fn a_mark_s_drop_waits_on_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"))
            .with_release_grace(std::time::Duration::from_secs(3600));
        let mark = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        // The lock held, as a write's fsync holds it.
        let held = guard.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(mark);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "the drop waited on the guard's lock"
        );
        drop(held);
    }

    /// Where the record cannot be written, the open fails: the caller runs no
    /// canary entry in that session.
    #[test]
    fn a_record_that_cannot_be_written_refuses_the_open() {
        let dir = tempfile::tempdir().unwrap();
        let nowhere = dir.path().join("no-such-folder").join(RECORD_FILE);
        let guard = CanaryGuard::start_in(nowhere, None, Some("capture_wait"));
        assert!(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .is_err()
        );
    }

    /// Review F1: `open` returns only after its record's NAME is on the disk,
    /// not its bytes alone: the rename flushed (the folder fsynced on Unix;
    /// on Windows `MOVEFILE_WRITE_THROUGH` and the renamed file's handle
    /// flushed). An OS crash inside the file system's commit window would
    /// otherwise leave the old record, a false clear. A flush that fails
    /// fails the open, and the caller runs the entries `unguarded`. Only the
    /// open pays the flush: losing any later write leaves an older record,
    /// which holds more. What NTFS does with the flush is AC5's forced
    /// bugcheck on a throwaway VM; this reads the order.
    #[test]
    fn open_returns_only_after_the_record_s_name_is_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let guard = guard_in(dir.path(), Some("capture_wait"));
        let before = crate::supervision::names_flushed();
        let mark = guard
            .open(bson::oid::ObjectId::new(), &[CaptureWait])
            .unwrap();
        assert_eq!(
            crate::supervision::names_flushed(),
            before + 1,
            "the open's write, flushed before open returned"
        );
        drop(mark);
        guard.clean_stop();
        assert_eq!(
            crate::supervision::names_flushed(),
            before + 1,
            "a release and a clean stop pay no flush"
        );
        assert!(on_disk(dir.path()).open.is_empty());

        // The flush fails after the rename: the open fails, so the session
        // runs none of its entries. The file may already name the session,
        // which a crash then reads as a hold: the conservative way round.
        crate::supervision::fail_next_name_flush();
        assert!(
            guard
                .open(bson::oid::ObjectId::new(), &[CaptureWait])
                .is_err()
        );
        assert_eq!(crate::supervision::names_flushed(), before + 1);
        assert!(guard.open_sessions().is_empty(), "nothing the guard runs");
    }

    /// The record sits beside the config, whatever the config is called.
    #[test]
    fn the_record_sits_beside_the_config() {
        assert_eq!(
            record_path(Path::new("/etc/roomler/config.toml")),
            Path::new("/etc/roomler").join(RECORD_FILE)
        );
    }
}
