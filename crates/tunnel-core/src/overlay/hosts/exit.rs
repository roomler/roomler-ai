// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5247 — the end of the process: the blocks that it wrote go out of the hosts file.
//!
//! No ladder does that. Each is in a task of the daemon's runtime, and that task is
//! dropped where it waits, or still at work while the process leaves. Without this the
//! names stayed in the file until the next start, and after an uninstall or for a
//! device that was removed there is none.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

/// How long an exit waits for its turn at the hosts file at most, and as long again
/// for a write that has begun. Both together are inside what a Windows service has
/// left of its 8 s behind the runtime's 3 s. An ephemeral device asks the server for
/// its removal before that, up to 3 s: there the service can end in the wait, and the
/// block stays as after a kill.
pub(super) const WAIT: Duration = Duration::from_secs(1);

/// A file that somebody else is at is asked for again inside the second of the two
/// ([`super::last_pass`]), which gets no longer by it.
const _: () = assert!(super::AT_THE_END.as_millis() < WAIT.as_millis());

/// What this process knows of a hosts file without a look at it. Never held over a
/// read or a write of the file, so an exit can always ask.
static FILES: Mutex<Vec<Known>> = Mutex::new(Vec::new());

struct Known {
    path: PathBuf,
    /// A block of ours is in it by the last pass, or may be: a write of one began,
    /// and nothing since says that it is out.
    ours: bool,
    /// The process ends. No ladder writes this file any more.
    ended: bool,
}

fn known<T>(path: &Path, with: impl FnOnce(&mut Known) -> T) -> T {
    let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    let at = files.iter().position(|f| f.path == path);
    let at = at.unwrap_or_else(|| {
        files.push(Known {
            path: path.to_owned(),
            ours: false,
            ended: false,
        });
        files.len() - 1
    });
    with(&mut files[at])
}

/// A ladder is about to write the file, with a block of ours in it or with none.
/// `false` where the process ends, and it does not. One step with what [`clear`] asks:
/// either that one sees this write and waits for it, or this one sees the end.
pub(super) fn may_write(path: &Path, ours: bool) -> bool {
    known(path, |f| {
        f.ours |= ours && !f.ended;
        !f.ended
    })
}

/// A pass over the file has ended, and left a block of ours in it or none.
pub(super) fn holds(path: &Path, ours: bool) {
    known(path, |f| f.ours = ours);
}

/// What the end of the process did to the hosts file.
#[derive(Debug, PartialEq, Eq)]
pub enum AtExit {
    /// Nothing: this process has no block in it, so it was not opened.
    Nothing,
    /// Our blocks are out of it.
    Cleared,
    /// They are still in it, and why. The next start takes them out.
    Left(String),
}

/// The process ends: take the blocks of all organisations out of the hosts file, if
/// this process has any there. No ladder writes it from here on.
///
/// It waits for the file for twice [`WAIT`] at most, so also a watchdog may call it.
pub fn at_exit() -> AtExit {
    clear(&super::hosts_path(), WAIT)
}

/// [`at_exit`] for the hosts file at `path`.
///
/// On a thread of its own, for neither the lock nor the file can be waited for with a
/// bound. A pass on its way ends first. One of the two takes the turn: the thread as it
/// begins, or this function as it gives up, and then the thread begins no more. So the
/// process never leaves in the middle of a write that began too late.
pub(super) fn clear(path: &Path, wait: Duration) -> AtExit {
    let ours = known(path, |f| {
        f.ended = true;
        f.ours
    });
    if !ours {
        return AtExit::Nothing;
    }
    let turn = Arc::new(AtomicBool::new(false));
    let (tell, told) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("hosts-at-exit".into())
        .spawn({
            let (path, turn) = (path.to_owned(), turn.clone());
            move || {
                let _ladders = super::ladders();
                if !turn.swap(true, Ordering::SeqCst) {
                    let _ = tell.send(super::take_out_all(&path));
                }
            }
        });
    if let Err(e) = spawned {
        return AtExit::Left(e.to_string());
    }
    let done = told
        .recv_timeout(wait)
        .or_else(|e| match turn.swap(true, Ordering::SeqCst) {
            true => told.recv_timeout(wait),
            false => Err(e),
        });
    match done {
        Ok(Ok(())) => AtExit::Cleared,
        Ok(Err(e)) => AtExit::Left(e.to_string()),
        Err(_) => AtExit::Left(format!("its turn did not come within {wait:?}")),
    }
}
