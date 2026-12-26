// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5216 — whether a restart that Windows Installer asks for has anything to do:
//! pure, so it is tested on every platform.
//!
//! Windows Installer makes a note that Windows has to restart the moment it leaves the
//! old `roomlerd.exe` to the next boot, and never looks again: the delete can be taken
//! out later in the same run ([`crate::pending_ops::plan`]) and the note stays. So a
//! file that was open for a moment made a run with windows ask for a restart, and a
//! silent one end 3010, on a device that was in order.
//!
//! The step after `InstallFinalize` asks what waits for the boot, not how the run went:
//! the two lists as they are then, against the ones from before the run changed
//! anything. It takes the note back only where nothing came during the run and no file
//! of the package waits. Every entry it cannot place counts as one that waits.

use crate::pending_ops::{self, Malformed, Replacement};

/// The immediate action after `InstallFinalize`.
pub const ACTION: &str = "DropNeedlessRestart";

/// The private property `ListInstalledFiles` leaves the lists from before the run in,
/// as [`remember`] writes them. A private name cannot be set from the command line.
pub const BEFORE_PROPERTY: &str = "RoomlerBootListBefore";

/// The tag in front of them. Without it nothing is known about before.
const TAG: &str = "v1:";

/// More operations than this are not remembered, and the restart stays asked for. A
/// machine has some tens at most.
const MOST: usize = 4096;

/// One operation as a number (FNV-1a over both strings, a null after each): enough to
/// know it again, and no path of anybody's in a property or in a log.
fn mark((src, dst): &pending_ops::Operation<'_>) -> u64 {
    let units = src.iter().chain(&[0]).chain(*dst).chain(&[0]);
    units
        .flat_map(|unit| unit.to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// What waits for the boot in both values, for [`waiting`] to compare with later.
/// `None` where it cannot be read or is too long: then the restart stays asked for.
pub fn remember(values: [&[u16]; 2]) -> Option<String> {
    let mut marks = Vec::new();
    for value in values {
        let operations = operations(value).ok()?;
        marks.extend(operations.iter().map(|op| format!("{:016x}", mark(op))));
    }
    (marks.len() <= MOST).then(|| format!("{TAG}{}", marks.join(" ")))
}

fn recall(before: &str) -> Option<Vec<u64>> {
    let marks = before.strip_prefix(TAG)?;
    marks
        .split_whitespace()
        .map(|mark| u64::from_str_radix(mark, 16).ok())
        .collect()
}

/// A value that is not there holds nothing.
fn operations(value: &[u16]) -> Result<Vec<pending_ops::Operation<'_>>, Malformed> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    pending_ops::operations(value)
}

/// What keeps the restart asked for.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// Files of the package and of Windows Installer's own, each once, without the
    /// folder.
    pub named: Vec<String>,
    /// How many entries of somebody else's came during the run. Their names are not
    /// ours to write into a log.
    pub others: usize,
}

impl Waiting {
    pub fn count(&self) -> usize {
        self.named.len() + self.others
    }
}

/// What waits for the boot now (`after`, both values) and either came during the run or
/// is a file of the package's (`listed`), whoever left it. `None` where the lists from
/// before are not there or one from after cannot be read.
///
/// One thing that comes during a run is known to need no restart: the delete of a copy
/// that an EARLIER install left to go over a file of ours (`older`), which
/// `DropOlderReplacements` and `DropFinishedReplacements` write in place of its rename.
/// Nothing ever ran from that copy. A file Windows Installer moved to `C:\Config.Msi`
/// is not such a thing: a program can still run from it.
pub fn waiting(
    before: &str,
    after: [&[u16]; 2],
    listed: &[String],
    older: &[Replacement],
) -> Option<Waiting> {
    let mut before = recall(before)?;
    let listed: Vec<String> = listed.iter().map(|p| pending_ops::normalize(p)).collect();
    let copies: Vec<String> = older
        .iter()
        .map(|(src, _)| pending_ops::normalize(src))
        .collect();
    let mut found = Waiting::default();
    for value in after {
        for op in operations(value).ok()? {
            let known = before.iter().position(|mark| *mark == self::mark(&op));
            if let Some(at) = known {
                before.swap_remove(at);
            }
            let text = |units: &[u16]| pending_ops::normalize(&String::from_utf16_lossy(units));
            let (src, dst) = (text(op.0), text(op.1));
            let target = if dst.is_empty() { &src } else { &dst };
            let ours = listed.contains(target);
            if !ours && (known.is_some() || (dst.is_empty() && copies.contains(&src))) {
                continue;
            }
            match name_to_say(target, &listed) {
                Some(name) if found.named.contains(&name) => {}
                Some(name) => found.named.push(name),
                None => found.others += 1,
            }
        }
    }
    Some(found)
}

/// The file's name, where it lies in the package's folder or in Windows Installer's own.
fn name_to_say(path: &str, listed: &[String]) -> Option<String> {
    let (folder, name) = path.rsplit_once('\\')?;
    let ours = listed
        .iter()
        .any(|file| file.rsplit_once('\\').is_some_and(|(at, _)| at == folder));
    (ours || folder.ends_with(r":\config.msi")).then(|| name.to_string())
}

/// Whether the command line asks for a restart in any case: `REBOOT=Force` (msiexec's
/// `/forcerestart`), by its first letter as Windows Installer reads it. Any value but
/// the two that hold one back counts as that.
pub fn restart_wanted(reboot: &str) -> bool {
    !matches!(
        reboot.trim().chars().next(),
        None | Some('s' | 'S' | 'r' | 'R')
    )
}

/// What the step does about the note, and its one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub take_back: bool,
    pub line: String,
}

/// `asked` is Windows Installer's note, `reboot` the property, `waits` what
/// [`waiting`] found.
pub fn verdict(asked: bool, reboot: &str, waits: Option<&Waiting>) -> Verdict {
    let (take_back, line) = match waits {
        _ if !asked => (false, "Windows Installer asks for no restart".to_string()),
        _ if restart_wanted(reboot) => (
            false,
            "the command line asks for a restart: it stays asked for".to_string(),
        ),
        None => (
            false,
            "what waits for the next start is not known: the restart stays asked for".to_string(),
        ),
        Some(waits) if waits.count() > 0 => {
            let mut who = waits.named.clone();
            if waits.others > 0 {
                who.push(format!("{} of another program's", waits.others));
            }
            let files = match waits.count() {
                1 => "1 file waits".to_string(),
                n => format!("{n} files wait"),
            };
            let line = format!(
                "{files} for the next start ({}): Windows asks, and a run without questions ends 3010",
                who.join(", ")
            );
            (false, line)
        }
        Some(_) => (
            true,
            "no file waits for the next start: no restart is asked for".to_string(),
        ),
    };
    Verdict { take_back, line }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMLERD: &str = r"C:\Program Files\Roomler\roomlerd.exe";
    const DELETE: &str = r"*1\??\C:\Program Files\Roomler\roomlerd.exe||";
    const OTHER: &str = r"*1\??\C:\Users\somebody\AppData\Local\Temp\old.dll||";
    const MOVED_ASIDE: &str = r"*1\??\C:\Config.Msi\17ad2.rbf||";
    const REPLACED: &str = concat!(
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\TBM1.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe|",
    );

    /// Both values as the registry holds them: `|` for each null, and nothing for a
    /// value that is not there.
    fn value(operations: &[&str]) -> Vec<u16> {
        if operations.is_empty() {
            return Vec::new();
        }
        let text = operations.concat() + "|";
        text.replace('|', "\0").encode_utf16().collect()
    }

    fn found(before: &[&str], after: &[&str]) -> Waiting {
        found_with(before, after, &[])
    }

    fn found_with(before: &[&str], after: &[&str], older: &[Replacement]) -> Waiting {
        let before = remember([&value(before), &[]]).unwrap();
        let listed = [ROOMLERD.to_string()];
        waiting(&before, [&value(after), &[]], &listed, older).unwrap()
    }

    fn named(names: &[&str]) -> Waiting {
        Waiting {
            named: names.iter().map(|name| name.to_string()).collect(),
            others: 0,
        }
    }

    /// The chance of #5216: the delete came and our own step took it out, so the lists
    /// are as before. Another product's restart was pending all along, and is neither
    /// hidden nor claimed.
    #[test]
    fn nothing_new_waits_after_a_file_was_open_for_a_moment() {
        assert_eq!(found(&[], &[]), Waiting::default());
        assert_eq!(found(&[OTHER], &[OTHER]), Waiting::default());
        // That product's own list got shorter meanwhile, or one entry moved.
        assert_eq!(found(&[OTHER, MOVED_ASIDE], &[OTHER]), Waiting::default());
        let before = remember([&value(&[OTHER]), &[]]).unwrap();
        let moved = waiting(&before, [&[], &value(&[OTHER])], &[], &[]);
        assert_eq!(moved, Some(Waiting::default()));
    }

    /// What waits in the second list counts as in the first, before the run and after it.
    #[test]
    fn the_second_list_is_compared_as_the_first_is() {
        let before = remember([&value(&[OTHER]), &value(&[MOVED_ASIDE])]).unwrap();
        let listed = [ROOMLERD.to_string()];
        let then = |second: &[&str]| {
            waiting(&before, [&value(&[OTHER]), &value(second)], &listed, &[]).unwrap()
        };
        assert_eq!(then(&[MOVED_ASIDE]), Waiting::default());
        assert_eq!(
            then(&[MOVED_ASIDE, REPLACED, r"C:\theirs||"]),
            Waiting {
                named: vec!["roomlerd.exe".into()],
                others: 1,
            }
        );
    }

    #[test]
    fn a_file_of_ours_that_waits_counts_whoever_left_it() {
        let roomlerd = named(&["roomlerd.exe"]);
        assert_eq!(found(&[], &[REPLACED]), roomlerd);
        assert_eq!(found(&[], &[DELETE]), roomlerd);
        // From before the run, and still there: the same package again over a held update.
        assert_eq!(found(&[REPLACED], &[REPLACED]), roomlerd);
        assert_eq!(found(&[DELETE, OTHER], &[OTHER, DELETE]), roomlerd);
    }

    #[test]
    fn what_came_during_the_run_counts_whosever_it_is() {
        // A program can still run from a file Windows Installer moved aside.
        assert_eq!(found(&[], &[MOVED_ASIDE]), named(&["17ad2.rbf"]));
        assert_eq!(found(&[MOVED_ASIDE], &[MOVED_ASIDE]), Waiting::default());
        let theirs = Waiting {
            named: Vec::new(),
            others: 1,
        };
        assert_eq!(found(&[], &[OTHER]), theirs);
        // The same entry once more is one that came.
        assert_eq!(found(&[OTHER], &[OTHER, OTHER]), theirs);
        // Nor is it the same one with the end of its first path at the start of its second.
        assert_eq!(found(&[r"C:\ab|c|"], &[r"C:\a|bc|"]), theirs);
    }

    /// Only the delete of the copy itself, and only of one that waited before the run.
    #[test]
    fn the_delete_of_an_older_copy_needs_no_restart() {
        let copy = r"*1\??\C:\Program Files\Roomler\TBM1.tmp||";
        let older = [(
            r"*1\??\C:\Program Files\Roomler\TBM1.tmp".to_string(),
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe".to_string(),
        )];
        assert_eq!(found_with(&[REPLACED], &[copy], &older), Waiting::default());
        assert_eq!(found(&[], &[copy]), named(&["tbm1.tmp"]));
        assert_eq!(
            found_with(&[REPLACED], &[REPLACED], &older),
            named(&["roomlerd.exe"])
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_is_no_answer() {
        let cut = value(&[r"*1\??\C:\a"]);
        assert_eq!(remember([&cut, &[]]), None);
        assert_eq!(waiting("v1:", [&cut, &[]], &[], &[]), None);
        assert_eq!(waiting("v1:", [&[], &cut], &[], &[]), None);
        for before in ["", "0123456789abcdef", "v1:not a number"] {
            assert_eq!(waiting(before, [&[], &[]], &[], &[]), None, "{before:?}");
        }
        let many = vec![OTHER; MOST + 1];
        assert_eq!(remember([&value(&many), &[]]), None);
        assert!(remember([&value(&many[1..]), &[]]).is_some());
    }

    #[test]
    fn the_note_goes_only_where_nothing_waits() {
        let nothing = Waiting::default();
        let held = Waiting {
            named: vec!["roomlerd.exe".into(), "17ad2.rbf".into()],
            others: 2,
        };
        // `/norestart` and the package's own REBOOT for a silent run hold a restart back.
        for reboot in ["", "ReallySuppress", "Suppress", "s", "R"] {
            let went = verdict(true, reboot, Some(&nothing));
            assert!(went.take_back, "{reboot}");
            assert_eq!(
                went.line,
                "no file waits for the next start: no restart is asked for"
            );
            let stays = verdict(true, reboot, Some(&held));
            assert!(!stays.take_back, "{reboot}");
            assert_eq!(
                stays.line,
                "4 files wait for the next start (roomlerd.exe, 17ad2.rbf, 2 of another program's): \
                 Windows asks, and a run without questions ends 3010"
            );
            assert!(!verdict(true, reboot, None).take_back, "{reboot}");
            assert!(!verdict(false, reboot, Some(&nothing)).take_back);
        }
        for reboot in ["Force", "F", "force", "Always", "1"] {
            assert!(!verdict(true, reboot, Some(&nothing)).take_back, "{reboot}");
        }
    }

    /// Nothing of a path but a file name of ours gets into a line, and no path at all
    /// into the property.
    #[test]
    fn no_path_of_a_persons_is_said() {
        let before = remember([&value(&[OTHER]), &[]]).unwrap();
        assert!(before.starts_with(TAG) && !before.contains("somebody"));
        let said = |after: &[&str]| verdict(true, "", Some(&found(&[], after))).line;
        assert_eq!(
            said(&[OTHER]),
            "1 file waits for the next start (1 of another program's): \
             Windows asks, and a run without questions ends 3010"
        );
        let both = said(&[OTHER, REPLACED]);
        assert!(
            both.starts_with("2 files wait for the next start (roomlerd.exe, 1 of"),
            "{both}"
        );
    }
}
