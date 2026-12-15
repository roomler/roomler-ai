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
//!    session's record is written whole and durably beside the config file
//!    ([`CanaryGuard::open`]). If it cannot be written, the session runs no
//!    canary entry at all (`<path>:unguarded`): a crash under it would leave
//!    nothing to hold it by.
//! 2. The record goes [`RELEASE_GRACE`] after the session's peer goes
//!    ([`CanaryMark`]'s drop: `AgentPeer`'s drop is the one point every end
//!    funnels through), so a crash while the session's media code winds down
//!    still holds; and at once at a clean stop ([`CanaryGuard::clean_stop`]:
//!    the graceful door and `run_end`'s deliberate ends).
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
//! A held entry lifts only when the list stops naming it (a kill push, a local
//! edit); naming it again is a new add, which the server asks `ADMINISTRATOR`
//! for.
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

/// The guard's record, beside the config file the daemon runs from.
pub const RECORD_FILE: &str = "rc-media-canary.json";

/// How long a session's record outlives its peer.
///
/// The peer's drop is where a session ends, but its media code winds down
/// after it: the pump is aborted and never awaited (`AgentPeer::stop_serving`),
/// and an encoder, a capture or a GPU context is released as its owner drops,
/// on whichever thread holds it. A crash in that teardown (a GPU path's
/// release) is a crash under the entry, so the record stays this long after
/// the drop. An unclean end inside the grace holds the entry, as any unclean
/// end does (the hub's ruling (a)); a clean stop inside it clears the record
/// at once, as any clean stop does. Zero in this crate's unit tests, which
/// read a release at once; `a_record_outlives_its_peer_by_the_grace` reads
/// the grace itself.
pub const RELEASE_GRACE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(30)
};

/// The record: the sessions running canary entries now, and the entries held.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    #[serde(default)]
    open: Vec<Open>,
    #[serde(default)]
    held: Vec<Held>,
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
}

/// A session's record, held by its peer: dropping it releases the record
/// [`RELEASE_GRACE`] later.
pub struct CanaryMark {
    guard: CanaryGuard,
    mark: u64,
}

impl Drop for CanaryMark {
    fn drop(&mut self) {
        let grace = self.guard.lock().grace;
        if grace.is_zero() {
            self.guard.release(self.mark);
            return;
        }
        // A thread of its own: the drop runs on the signalling loop's task,
        // which must not wait out the grace.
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

impl CanaryGuard {
    /// The start's guard, for a daemon running from `config_path` whose
    /// `rc_media_canary` reads `canary` now. Every session the record still
    /// holds open did not end before this run: its entries are held, each
    /// with a WARN. A held entry `canary` no longer names is lifted.
    ///
    /// A record that cannot be read or parsed tells nothing about the last
    /// run, so every entry `canary` names is held, as after a crash: the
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

    /// This guard with a release grace of its own (tests of the grace).
    #[cfg(test)]
    fn with_release_grace(self, grace: Duration) -> Self {
        self.lock().grace = grace;
        self
    }

    /// The entries of `canary` this guard holds, each refused
    /// [`Refusal::Crashed`]; a held entry `canary` no longer names is lifted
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

    /// The held entries `canary` names, `<entry>:crashed`, for the config
    /// report (`ConfigReport::held`); a held entry it no longer names is
    /// lifted first.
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
    /// default): its record, written whole and durably. `Err` when it could
    /// not be written, and the session must then run none of them. The mark
    /// releases the record when dropped.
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
        inner.write(&next)?;
        inner.record = next;
        drop(inner);
        Ok(CanaryMark {
            guard: self.clone(),
            mark,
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
    pub fn clean_stop(&self) {
        let mut inner = self.lock();
        if !inner.record.open.is_empty() {
            inner.record.open.clear();
            inner.save_or_say("a clean stop");
        }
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

    /// Lift each held entry `canary` does not name; `true` when one went.
    fn lift_unnamed(&mut self, canary: &Entries) -> bool {
        let before = self.record.held.len();
        self.record.held.retain(|h| {
            let keep = named(canary).any(|n| n == h.entry);
            if !keep {
                tracing::info!(
                    entry = %h.entry,
                    "FR-167 D23: rc_media_canary no longer names a held entry; the hold is lifted \
                     (naming it again is a new add)"
                );
            }
            keep
        });
        self.record.held.len() != before
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        let body =
            serde_json::to_vec(record).map_err(|e| format!("encoding the canary record: {e}"))?;
        crate::supervision::write_whole_in(
            self.machine.as_deref(),
            &self.path,
            &body,
            "rc_media_canary guard record",
        )
    }

    fn save_or_say(&self, what: &str) {
        if let Err(e) = self.write(&self.record) {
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

    /// The hub's ruling (a): an unclean OS restart is no alibi. The guard
    /// reads no boot id and no host's word: the record left behind holds,
    /// whatever ended the run, and only a session's end or a clean stop
    /// clears it.
    #[test]
    fn an_unclean_os_restart_holds_as_a_crash_does() {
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

    /// The hold lifts when the list stops naming the entry (a kill push, a
    /// local edit), and only then: `none`, a blank, a shorter list. Naming it
    /// again later runs it, which is the server's new add.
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

    /// A record that does not parse tells nothing about the last run: every
    /// entry the list names is held, and the file is written fresh.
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

    /// The record sits beside the config, whatever the config is called.
    #[test]
    fn the_record_sits_beside_the_config() {
        assert_eq!(
            record_path(Path::new("/etc/roomler/config.toml")),
            Path::new("/etc/roomler").join(RECORD_FILE)
        );
    }
}
