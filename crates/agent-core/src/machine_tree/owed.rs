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
//! ⚠️ Whoever seals a folder settles what is owed first. A folder whose DACL is
//! another by then is owed no longer.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::held::{HeldPath, Seal};
use super::{
    Asks, Closes, Held, MachineTree, PLANT, Refusal, closed_as_found, open_walked, security,
    still_closed, win,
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
    /// It is not there, or a write has set its DACL since.
    Over,
    Held(String),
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

    fn write_back(&self, tree: &MachineTree, until: Deadline) -> Tried {
        let path = self.path(tree);
        let base = tree.program_data();
        let entry = match open_walked(base, &path, win::Kind::Dir, Asks::Write, until) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Tried::Over,
            Err(why) => return Tried::Failed(why),
        };
        let now = match win::read_found(&entry.file) {
            Ok((_, dacl)) => dacl,
            Err(e) => return Tried::Failed(format!("{}: {e}", path.display())),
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
    These(Vec<Owed>),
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
            Ok(owed) if !owed.is_empty() => Noted::These(owed),
            _ => Noted::Nothing,
        },
        Err(not) if not.held => Noted::Held(not.why),
        Err(_) => Noted::Nothing,
    }
}

/// Note `owed` in the machine folder of `base`'s tree at `folder`, whoever
/// owns it: the close holds it as the keep-aside does. What is at the name and
/// is nothing that [`read`] would believe is moved aside first.
pub(super) fn note(base: &Path, folder: &Path, owed: &[Owed]) -> Result<(), String> {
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
    Ok(())
}

/// Take the note out: nothing is owed.
pub(super) fn forget(base: &Path, folder: &Path) -> Result<(), String> {
    match HeldPath::machine_for_the_keep_aside(base, folder) {
        Ok(Some(held)) => held.remove_file(NAME).map(drop).map_err(|e| e.to_string()),
        Ok(None) => Ok(()),
        Err(refusal) => Err(refusal.to_string()),
    }
}

/// Write back what is owed under `tree`. `Err`: something still is, and why.
/// One that fails for another reason than a program that has it open is given
/// up, with a WARN, as a write-back that fails at the save's own end is.
pub(super) fn settle(tree: &MachineTree) -> Result<(), String> {
    let owed = match read(tree) {
        Noted::Nothing => return Ok(()),
        Noted::Held(why) => return Err(why),
        Noted::These(owed) => owed,
    };
    let before = owed.len();
    let mut why = Ok(());
    let mut left = Vec::new();
    for one in owed {
        let path = one.path(tree);
        match one.write_back(tree, tree.deadline()) {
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
            Tried::Failed(e) => super::stays_closed(&path, &e),
        }
    }
    let (base, folder) = (tree.program_data(), tree.folder());
    if left.is_empty() {
        // Gone before anything is sealed: see the module's own words.
        return forget(base, folder);
    }
    if left.len() != before {
        note(base, folder, &left)?;
    }
    why
}

/// Whether something is owed under `tree`: then it is not the machine's, for
/// it was not as found.
pub(super) fn still_owed(tree: &MachineTree) -> Result<(), Refusal> {
    match read(tree) {
        Noted::Nothing => Ok(()),
        Noted::Held(why) => Err(Refusal::Held(why)),
        Noted::These(owed) => {
            let names: Vec<String> = owed
                .iter()
                .map(|one| one.path(tree).display().to_string())
                .collect();
            Err(Refusal::NotPrivate(format!(
                "{} was not the machine's alone before a save closed it, and is not yet written \
                 back as it was found",
                names.join(" and ")
            )))
        }
    }
}
