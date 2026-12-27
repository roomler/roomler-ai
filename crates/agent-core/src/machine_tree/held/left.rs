// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What a write in a held folder can leave behind: the file it made, under its
//! temporary name. Another program had it open when the write ended, or the
//! process ended in the middle of it. A later write in the same folder takes it
//! out.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{HeldPath, dispose_while, id_of, win};
use crate::no_wait::{self, Deadline};

/// A temporary file is left alone for so long after its last write: a writer
/// that goes by path (FR-145's switch off) has it closed for a moment before it
/// renames it.
const IN_THE_MAKING: i64 = 600;

/// The folders in which this process has found nothing left, so that not every
/// write reads its folder.
static CLEAN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn clean() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    CLEAN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A write has left its file in `folder`.
pub(super) fn one_is_left(folder: &Path) {
    clean().remove(folder);
}

/// Take out what earlier writes left in `folder`, once a write has gone
/// through. Each file is asked for once. One that somebody has open stays for
/// the next write, whoever that is: a writer has its own open until it is
/// renamed.
pub(super) fn take_out(folder: &HeldPath) {
    if clean().contains(folder.path()) {
        return;
    }
    let Ok(entries) = folder.entries() else {
        return;
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let old = now.map_or(0, |now| now.as_secs() as i64) - IN_THE_MAKING;
    let until = Deadline::one_ask();
    let mut stays = false;
    for left in entries {
        if left.is_dir || left.is_link || !is_temporary(&left.name) {
            continue;
        }
        // Nobody has it, asked first: then nobody renames it either, and what
        // still has this name is what was left.
        let still = || {
            !no_wait::others_have(folder.handle(), &left.name)
                && folder
                    .entries()
                    .is_ok_and(|now| now.iter().any(|e| e.id == left.id && e.name == left.name))
        };
        let gone = left.modified_unix < old
            && win::open_below(folder.handle(), &left.name, true, until).is_ok_and(|file| {
                file.is_none_or(|file| {
                    id_of(&file).is_ok_and(|id| id == left.id)
                        && dispose_while(&file, still, until).unwrap_or(false)
                })
            });
        stays |= !gone;
    }
    if !stays {
        clean().insert(folder.path().to_path_buf());
    }
}

/// `<name>.<pid>-<count>.tmp`, as [`HeldPath::write_file`] names its file, or
/// `<name>.tmp.<pid>`, as a save of the config does.
fn is_temporary(name: &str) -> bool {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let of_a_write = name
        .strip_suffix(".tmp")
        .and_then(|name| name.rsplit_once('.'))
        .and_then(|(_, by)| by.split_once('-'));
    let of_a_save = name.rsplit_once(".tmp.");
    of_a_write.is_some_and(|(pid, count)| number(pid) && number(count))
        || of_a_save.is_some_and(|(_, pid)| number(pid))
}
