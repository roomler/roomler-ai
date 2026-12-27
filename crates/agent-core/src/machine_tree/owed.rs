// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What a save still owes: a folder it closed while it judged what the folder
//! holds ([`Closed`]), and has not written back.
//!
//! Before a save writes back the first of them it notes their DACLs as found in
//! one sealed file of the machine folder ([`note`]), and takes the note out
//! when each is written back ([`forget`]). One that another program has open
//! just then stays noted. Whoever comes next writes it back ([`settle`]): the
//! repair of a start or of a tick, or the next save, each before it reads
//! anything else.
//!
//! Until then the folder counts as what it was found as ([`still_owed`]).
//!
//! ⚠️ A folder that is written back may keep this process out again, as it was
//! found. So the note goes by a handle to the file itself that was there before,
//! never by a new way to it, and one that stays all the same stops nobody.
//!
//! ⚠️ Whoever seals a folder settles what is owed first. A folder whose DACL is
//! another by then is owed no longer.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use super::held::{HeldPath, Seal, dispose};
use super::{
    Asks, Closes, Held, MachineTree, PLANT, Refusal, closed_as_found, open_entry, open_walked,
    security, still_closed, win,
};
use crate::no_wait::{self, Deadline};

/// The file in the machine folder that names what is owed.
pub(super) const NAME: &str = "closed-by-a-save.json";

/// More than three folders' DACLs take.
const MAX_LEN: u64 = 256 * 1024;

/// One folder that is owed its DACL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Owed {
    which: Closes,
    /// Its DACL as found, in SDDL, and whether it was protected.
    found: String,
    protected: bool,
    /// Its DACL as the close left it, in SDDL.
    closed: String,
    /// Whether the close kept an owner out who is not an administrator.
    to_its_owner: bool,
}

/// What became of one that was owed.
enum Tried {
    Done,
    /// It is not there, or its DACL is another by now: as found, or as a write
    /// has set it since.
    Over,
    Held(String),
    /// It cannot be looked at. The close lets SYSTEM and Administrators do that.
    NotRead(String),
    Failed(String),
}

impl Owed {
    /// `None` when it is not known how the close left the folder.
    pub(super) fn of(held: &Held) -> Option<Self> {
        Some(Self {
            which: held.which,
            found: held.found_dacl.clone(),
            protected: held.found.protected,
            closed: held.closed_dacl.clone()?,
            to_its_owner: held.to_its_owner,
        })
    }

    fn path(&self, tree: &MachineTree) -> PathBuf {
        match self.which {
            Closes::Parent => tree.parent().to_path_buf(),
            Closes::Folder => tree.folder().to_path_buf(),
            Closes::Keys => tree.keys(),
        }
    }

    /// The folder, to be written back. `Err`: what became of it instead.
    fn open(&self, tree: &MachineTree, until: Deadline) -> Result<win::Entry, Tried> {
        let (base, path) = (tree.program_data(), self.path(tree));
        match open_walked(base, &path, win::Kind::Dir, Asks::Write, until) {
            Ok(Some(entry)) => Ok(entry),
            Ok(None) => Err(Tried::Over),
            Err(not) if not.held => Err(Tried::Held(not.why)),
            Err(not) => Err(Tried::NotRead(not.why)),
        }
    }

    fn write_back(&self, path: &Path, entry: &win::Entry, until: Deadline) -> Tried {
        let now = match win::read_found(&entry.file) {
            Ok((_, dacl)) => dacl,
            Err(e) => return Tried::NotRead(format!("{}: {e}", path.display())),
        };
        if !still_closed(self.to_its_owner, &self.closed, &now) {
            return Tried::Over;
        }
        match win::set_own(&entry.file, &self.found, self.protected, until) {
            Ok(()) => Tried::Done,
            Err(e) if no_wait::is_held(&e) => Tried::Held(format!("{}: {e}", path.display())),
            Err(e) => Tried::Failed(format!("{}: {e}", path.display())),
        }
    }
}

/// What the file says.
enum Noted {
    /// It is not there, or it is no administrator's.
    Nothing,
    /// With the file, open as it was read.
    These(Vec<Owed>, File),
    /// Another program has it open.
    Held(String),
}

/// Read as it was found, on one handle: a file that another account could have
/// written says nothing.
fn read(tree: &MachineTree) -> Noted {
    let path = tree.folder().join(NAME);
    let until = tree.deadline();
    let file = match win::open_until(&path, win::Kind::File, true, false, until) {
        Ok(Some(file)) => file,
        Ok(None) => return Noted::Nothing,
        Err(not) if not.held => return Noted::Held(not.why),
        Err(_) => return Noted::Nothing,
    };
    let what = path.display().to_string();
    let judged =
        security(&path, &file).map(|sd| closed_as_found(&sd, PLANT, &what, win::is_administrator));
    if !matches!(judged, Ok(Ok(()))) {
        return Noted::Nothing;
    }
    match win::read_to_end(&file.file, &path, MAX_LEN, until) {
        Ok(bytes) => match serde_json::from_slice::<Vec<Owed>>(&bytes) {
            Ok(owed) if !owed.is_empty() => Noted::These(owed, file.file),
            _ => Noted::Nothing,
        },
        Err(not) if not.held => Noted::Held(not.why),
        Err(_) => Noted::Nothing,
    }
}

/// A note that was made.
pub(super) struct Note {
    /// How many folders it names.
    pub(super) names: usize,
    /// Its own handle, which may delete it.
    file: File,
}

impl Note {
    /// Take it out: nothing is owed.
    pub(super) fn forget(self) -> std::io::Result<()> {
        dispose(&self.file, Deadline::for_a_start())
    }
}

/// Note `owed` in the machine folder of `base`'s tree at `folder`, whoever
/// owns it: the close holds it as the keep-aside does. What is at the name and
/// is nothing that [`read`] would believe is moved aside first.
pub(super) fn note(base: &Path, folder: &Path, owed: &[Owed]) -> Result<Note, String> {
    let bytes = serde_json::to_vec(owed).map_err(|e| e.to_string())?;
    let held = HeldPath::machine_for_the_keep_aside(base, folder)
        .map_err(|refusal| refusal.to_string())?
        .ok_or_else(|| format!("{} is not there", folder.display()))?;
    held.make_way(NAME, |sd| {
        closed_as_found(sd, PLANT, NAME, win::is_administrator).is_ok()
    })
    .and_then(|()| held.write_file(NAME, &bytes, Seal::Private))
    .map_err(|refusal| refusal.to_string())?;
    #[cfg(test)]
    super::test_support::give_to_this_account(&folder.join(NAME));
    let below = &held.folder().entry.file;
    match win::open_below(below, NAME, true, Deadline::for_a_start()) {
        Ok(Some(file)) => Ok(Note {
            names: owed.len(),
            file,
        }),
        Ok(None) => Err(format!("{NAME} is gone")),
        Err(why) => Err(format!("{NAME} {why}")),
    }
}

/// Write back what is owed under `tree`. `Err`: something still is, or the note
/// itself is in use, and why: another program has it open, and nothing else is an
/// `Err`. One that fails for another reason is given up, with a WARN, as a
/// write-back that fails at the save's own end is.
pub(super) fn settle(tree: &MachineTree) -> Result<(), String> {
    let (owed, file) = match read(tree) {
        Noted::Nothing => return Ok(()),
        Noted::Held(why) => return Err(why),
        Noted::These(owed, file) => (owed, file),
    };
    let before = owed.len();
    let mut why = Ok(());
    let mut left = Vec::new();
    // ⚠️ All of them open before the first is written back: that one, as it was
    // found, may let this process no further.
    let opened: Vec<_> = owed
        .into_iter()
        .map(|one| (one.open(tree, tree.deadline()), one))
        .collect();
    for (entry, one) in opened {
        let path = one.path(tree);
        let tried = entry.map(|entry| one.write_back(&path, &entry, tree.deadline()));
        match tried.unwrap_or_else(|instead| instead) {
            Tried::Done => tracing::info!(
                path = %path.display(),
                "machine tree: written back as it was found, now that no other program has it open"
            ),
            Tried::Over => tracing::debug!(
                path = %path.display(),
                "machine tree: owed no longer; its DACL is another by now, or it is gone"
            ),
            Tried::Held(e) => {
                why = Err(e);
                left.push(one);
            }
            Tried::NotRead(e) => tracing::warn!(
                path = %path.display(), %e,
                "machine tree: a folder that a save closed cannot be looked at; it is left as it \
                 is, and owed no longer"
            ),
            Tried::Failed(e) => super::stays_closed(&path, &e),
        }
    }
    let path = tree.folder().join(NAME);
    if left.is_empty() {
        // Gone before anything is sealed: see the module's own words. It is the
        // file that was read, and no other.
        let until = tree.deadline();
        let to_delete = no_wait::to_be_ended(&file, until);
        drop(file);
        return match to_delete.and_then(|file| dispose(&file, until)) {
            Err(e) if no_wait::is_held(&e) => Err(format!("{}: {e}", path.display())),
            Err(e) => {
                stays(&path, &e);
                Ok(())
            }
            Ok(()) => Ok(()),
        };
    }
    // Closed, or no other could take its name.
    drop(file);
    if left.len() != before
        && let Err(e) = note(tree.program_data(), tree.folder(), &left)
    {
        // The note stays, and it names each of them.
        tracing::debug!(%e, "machine tree: more folders stay noted than are owed");
    }
    why
}

/// Said once of the note at `path`, which every pass meets.
pub(super) fn stays(path: &Path, e: &std::io::Error) {
    static SAID: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    if said.insert(path.to_path_buf()) {
        tracing::warn!(
            path = %path.display(), %e,
            "machine tree: the note of the folders a save closed stays, though none is owed any \
             more; every pass tries to delete it"
        );
    }
}

/// Whether something is owed under `tree`: then it is not the machine's, for
/// it was not as found. A noted folder that is closed no longer is judged as it
/// is, by whoever asks, and the note says nothing of it. So is one that may not
/// be looked at: the check opens it in the same way, and refuses it for that.
pub(super) fn still_owed(tree: &MachineTree) -> Result<(), Refusal> {
    let owed = match read(tree) {
        Noted::Nothing => return Ok(()),
        Noted::Held(why) => return Err(Refusal::Held(why)),
        Noted::These(owed, _) => owed,
    };
    let mut names = Vec::new();
    for one in owed {
        let path = one.path(tree);
        let folder = match open_entry(tree, &path, win::Kind::Dir, false) {
            Ok(Some(folder)) => folder,
            Err(Refusal::Held(why)) => return Err(Refusal::Held(why)),
            Ok(None) | Err(_) => continue,
        };
        let now = win::read_found(&folder.file);
        if now.is_ok_and(|(_, now)| still_closed(one.to_its_owner, &one.closed, &now)) {
            names.push(path.display().to_string());
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    Err(Refusal::NotPrivate(format!(
        "{} was not the machine's alone before a save closed it, and is not yet written back as \
         it was found",
        names.join(" and ")
    )))
}
