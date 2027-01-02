// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4196 — the file operations Windows runs at the next boot, and which of them
//! would delete a file this install has just put in place: pure, so it is
//! tested on every platform.
//!
//! Windows keeps them in two `REG_MULTI_SZ` values under
//! `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager` ([`VALUES`]), and
//! the session manager runs them at the next boot, before any service starts.
//! An operation is two strings, a source and a destination, and an EMPTY
//! destination means: delete the source. So the value holds empty strings in
//! the middle, which a plain multi-string reader drops
//! (`roomler-msi-ca`'s `split_multi_sz` does). Here every string is kept as the
//! value holds it, as UTF-16, and a value rebuilt from all of its operations is
//! the value itself, byte for byte ([`encode`]).
//!
//! `MoveFileEx` writes a path as `\??\C:\…`; on Windows 11 build 26200 it puts
//! `*1` in front, and `*1!` in front of a destination it may replace (measured
//! in the #4196 lab). [`normalize`] takes those off before a path is compared.

/// The two values the session manager runs at boot.
pub const VALUES: [&str; 2] = [
    "PendingFileRenameOperations",
    "PendingFileRenameOperations2",
];

/// The key both values live under, below `HKEY_LOCAL_MACHINE`.
pub const SESSION_MANAGER: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager";

/// The immediate action that lists the files this install leaves in place.
pub const LIST_ACTION: &str = "ListInstalledFiles";

/// The deferred action that takes their pending deletes out. Its name is also
/// the property its `CustomActionData` comes from.
///
/// It sorts after `RegisterService` on purpose: WiX v3 numbers the actions
/// scheduled after the same action in the order of their names, depth first,
/// so this one comes after every action scheduled after `InstallFiles` and
/// leaves their numbers as `docs/installation.md` records them.
pub const SPARE_ACTION: &str = "SpareInstalledFiles";

/// What joins the listed paths in `CustomActionData`: no Windows path holds it.
pub const LIST_SEPARATOR: char = '|';

/// Every file of the MSI with its component and that component's directory, its key and
/// its version.
pub const FILES_QUERY: &str = "SELECT `File`.`FileName`, `Component`.`Component`, \
     `Component`.`Directory_`, `File`.`File`, `File`.`Version` FROM `File`, `Component` \
     WHERE `File`.`Component_` = `Component`.`Component`";

/// `INSTALLSTATE_LOCAL` (msi.h).
pub const LOCAL: i32 = 3;
/// `INSTALLSTATE_UNKNOWN` (msi.h): no action on the component.
pub const UNKNOWN: i32 = -1;

/// Whether a component's files are on this machine once the install ends: it is
/// being installed locally, or it is installed locally and this run leaves it
/// alone (a maintenance run). A component being removed, or one that is not
/// installed and stays so, is not.
pub fn stays_local(installed: i32, action: i32) -> bool {
    action == LOCAL || (action == UNKNOWN && installed == LOCAL)
}

/// The long name in the File table's `FileName`, which holds `short|long` when
/// the two differ.
pub fn long_name(file_name: &str) -> &str {
    file_name.rsplit('|').next().unwrap_or(file_name)
}

/// A file's full path from its directory's target path (which ends with a
/// separator) and its name.
pub fn file_path(directory: &str, name: &str) -> String {
    if directory.ends_with('\\') {
        format!("{directory}{name}")
    } else {
        format!("{directory}\\{name}")
    }
}

/// The listed paths as one `CustomActionData` value.
pub fn join_list(paths: &[String]) -> String {
    paths.join(&LIST_SEPARATOR.to_string())
}

/// The paths of a `CustomActionData` value; empty entries are skipped.
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(LIST_SEPARATOR)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// Why a value is left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    /// It does not end with the null that closes its last string and the one
    /// that closes the list.
    Unterminated,
    /// Its strings do not pair up into operations.
    Unpaired,
}

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Malformed::Unterminated => "it does not end with two nulls",
            Malformed::Unpaired => "its strings do not pair up into operations",
        })
    }
}

/// One pending operation as the value holds it: a source and a destination,
/// the destination empty for a delete.
pub type Operation<'a> = (&'a [u16], &'a [u16]);

/// The value's operations, each string exactly as the value holds it. A value
/// that cannot be read as pairs is an error, and nothing here ever writes one.
pub fn operations(value: &[u16]) -> Result<Vec<Operation<'_>>, Malformed> {
    // Every string closed by a null, and the list by one more.
    let [body @ .., 0, 0] = value else {
        return Err(Malformed::Unterminated);
    };
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let strings: Vec<&[u16]> = body.split(|&unit| unit == 0).collect();
    if !strings.len().is_multiple_of(2) {
        return Err(Malformed::Unpaired);
    }
    Ok(strings
        .chunks_exact(2)
        .map(|pair| (pair[0], pair[1]))
        .collect())
}

/// A value from operations: each string with its null, then the list's.
/// `encode(&operations(v)?) == v` for every value `operations` reads, the
/// empty list (two nulls) included.
pub fn encode(operations: &[Operation<'_>]) -> Vec<u16> {
    if operations.is_empty() {
        return vec![0, 0];
    }
    let mut out = Vec::with_capacity(
        operations
            .iter()
            .map(|(src, dst)| src.len() + dst.len() + 2)
            .sum::<usize>()
            + 1,
    );
    for (src, dst) in operations {
        out.extend_from_slice(src);
        out.push(0);
        out.extend_from_slice(dst);
        out.push(0);
    }
    out.push(0);
    out
}

/// A path made comparable: the `*N` marker, the `!` of a destination that may
/// be replaced and the `\??\` prefix taken off, in lowercase, as Windows
/// compares paths without regard to case.
pub fn normalize(name: &str) -> String {
    let mut rest = name;
    if let Some(after) = rest.strip_prefix('*') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            rest = &after[digits..];
        }
    }
    rest = rest.strip_prefix('!').unwrap_or(rest);
    rest = rest.strip_prefix(r"\??\").unwrap_or(rest);
    rest.to_lowercase()
}

fn normalize_units(name: &[u16]) -> String {
    normalize(&String::from_utf16_lossy(name))
}

/// Every path a rename in this value puts a file at, normalized; none for a
/// value that cannot be read.
pub fn renamed_onto(value: &[u16]) -> Vec<String> {
    operations(value)
        .map(|ops| {
            ops.iter()
                .filter(|(_, dst)| !dst.is_empty())
                .map(|(_, dst)| normalize_units(dst))
                .collect()
        })
        .unwrap_or_default()
}

/// What to do with one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The deletes taken out, each source as the value names it.
    pub dropped: Vec<String>,
    /// The deletes of a listed file that stay, because a later operation puts
    /// a file at that path: a replacement whose first step is the delete.
    pub replaced: Vec<String>,
    /// The deletes put in front of an older replacement of the same path; only
    /// [`plan_rollback`] moves one.
    pub moved: Vec<String>,
    /// How many operations the value holds once the plan is applied.
    pub left: usize,
    /// The value without the dropped operations and with the moved ones in
    /// their new place, every string as it was; `None` when nothing is dropped
    /// or moved, and empty when no operation is left, which deletes the value,
    /// as the session manager does once it has run them.
    pub rewritten: Option<Vec<u16>>,
}

/// Take out every delete whose source is one of `listed`, the files this
/// install leaves in place, unless a LATER operation of the same value, or
/// any rename in `renamed_elsewhere` (the other value's, as [`renamed_onto`]
/// gives them), puts a file at that same path: then the delete is the first
/// half of a replacement, and the file that replacement brings is the one the
/// install wants. Nothing else changes: a rename is never touched, whatever
/// its paths, and every operation kept stays where it was, byte for byte.
pub fn plan(
    value: &[u16],
    listed: &[String],
    renamed_elsewhere: &[String],
) -> Result<Plan, Malformed> {
    sorted_out(value, listed, renamed_elsewhere, false)
}

/// #5113 — [`plan`] for a rollback, where an older replacement is pending:
/// a delete that nothing completes goes in FRONT of that replacement, and only
/// where there is none is it dropped.
///
/// Right after this Windows Installer undoes the old product's removal, and
/// that undo takes the first delete of the path out, whoever left it. With this
/// install's own in front it takes that one, and the older replacement keeps
/// its delete: without it the rename, which has no `!`, finds a file at the
/// path and does nothing, and the boot leaves the file from before the installed
/// product's own.
///
/// "In front" is the first operation up to the last rename onto the path that is
/// a delete of it or Windows Installer's own rename onto it. In front of a delete
/// one more changes nothing at the boot, taken back or not. In front of a rename
/// with no delete of its own (the undo of this install's own copy took it, or an
/// earlier rollback) it is the delete that rename needs. Somebody else's rename
/// with no delete is never given one.
///
/// Not for an install that goes on: there [`plan`]'s drop is right, because the
/// older replacement is what has to have no effect.
pub fn plan_rollback(
    value: &[u16],
    listed: &[String],
    renamed_elsewhere: &[String],
) -> Result<Plan, Malformed> {
    sorted_out(value, listed, renamed_elsewhere, true)
}

fn sorted_out(
    value: &[u16],
    listed: &[String],
    renamed_elsewhere: &[String],
    in_front: bool,
) -> Result<Plan, Malformed> {
    let ops = operations(value)?;
    let listed: Vec<String> = listed.iter().map(|p| normalize(p)).collect();
    let onto: Vec<Option<String>> = ops
        .iter()
        .map(|(_, dst)| (!dst.is_empty()).then(|| normalize_units(dst)))
        .collect();
    // Where an older replacement of `path` starts.
    let front = |path: &String| -> Option<usize> {
        let last = onto.iter().rposition(|p| p.as_ref() == Some(path))?;
        (0..=last).find(|&at| match &onto[at] {
            None => normalize_units(ops[at].0) == *path,
            Some(p) => p == path && is_installers_copy(&normalize_units(ops[at].0), path),
        })
    };
    // Each operation that stays, by the place it goes to: its own, or the front
    // of an older replacement. The sort is stable, and a moved one sorts before
    // what is there.
    let mut kept: Vec<((usize, bool), Operation<'_>)> = Vec::with_capacity(ops.len());
    let (mut dropped, mut replaced, mut moved) = (Vec::new(), Vec::new(), Vec::new());
    for (at, &(src, dst)) in ops.iter().enumerate() {
        let mut place = (at, true);
        if dst.is_empty() && !src.is_empty() {
            let path = normalize_units(src);
            if listed.contains(&path) {
                let named = String::from_utf16_lossy(src);
                if onto[at + 1..].iter().flatten().any(|p| *p == path) {
                    replaced.push(named);
                } else if let Some(to) = in_front.then(|| front(&path)).flatten() {
                    moved.push(named);
                    place = (to, false);
                } else if renamed_elsewhere.contains(&path) {
                    replaced.push(named);
                } else {
                    dropped.push(named);
                    continue;
                }
            }
        }
        kept.push((place, (src, dst)));
    }
    kept.sort_by_key(|(place, _)| *place);
    let kept: Vec<Operation<'_>> = kept.into_iter().map(|(_, op)| op).collect();
    let rewritten = match (dropped.is_empty() && moved.is_empty(), kept.is_empty()) {
        (true, _) => None,
        (false, true) => Some(Vec::new()),
        (false, false) => Some(encode(&kept)),
    };
    Ok(Plan {
        dropped,
        replaced,
        moved,
        left: kept.len(),
        rewritten,
    })
}

/// #5113 — the commit action that takes out what an EARLIER install left for a
/// file this one puts in place. Its name is also the property its
/// `CustomActionData` comes from, which `ListInstalledFiles` sets only where
/// there is such an operation, so nowhere else does the action run.
pub const OLDER_ACTION: &str = "DropOlderReplacements";

/// #5113 — the rollback action that runs [`plan_rollback`] on the same files,
/// set and scheduled in the same way.
pub const SPARE_ROLLBACK_ACTION: &str = "SpareInstalledFilesOnRollback";

/// A pending rename onto an installed file: its source and its destination, as
/// the value names them.
pub type Replacement = (String, String);

/// Every rename in this value that puts a file at one of `listed`, in order;
/// none for a value that cannot be read.
pub fn replacements_of(value: &[u16], listed: &[String]) -> Vec<Replacement> {
    let listed: Vec<String> = listed.iter().map(|p| normalize(p)).collect();
    operations(value)
        .unwrap_or_default()
        .into_iter()
        .filter(|(src, dst)| {
            !src.is_empty() && !dst.is_empty() && listed.contains(&normalize_units(dst))
        })
        .map(|(src, dst)| (String::from_utf16_lossy(src), String::from_utf16_lossy(dst)))
        .collect()
}

/// The replacements as one `CustomActionData` value, source and destination in
/// turn.
pub fn join_replacements(older: &[Replacement]) -> String {
    let paths: Vec<String> = older
        .iter()
        .flat_map(|(src, dst)| [src.clone(), dst.clone()])
        .collect();
    join_list(&paths)
}

/// The replacements of a `CustomActionData` value; none for one whose paths do
/// not pair up.
pub fn split_replacements(value: &str) -> Vec<Replacement> {
    let paths = split_list(value);
    if !paths.len().is_multiple_of(2) {
        return Vec::new();
    }
    paths
        .chunks_exact(2)
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect()
}

/// The files `older` puts something at, each once, as [`plan`] takes them.
pub fn replaced_files(older: &[Replacement]) -> Vec<String> {
    let mut files: Vec<String> = older.iter().map(|(_, dst)| normalize(dst)).collect();
    files.sort();
    files.dedup();
    files
}

/// Whether a rename's source is Windows Installer's own copy of the file it
/// replaces: `TBM….tmp`, in the folder of that file (measured in #5113). No
/// one else needs it once the rename is gone. Both paths normalized.
fn is_installers_copy(source: &str, destination: &str) -> bool {
    let folder = |path: &str| path.rfind('\\').map(|at| at + 1);
    match (folder(source), folder(destination)) {
        (Some(at), Some(to)) => {
            let name = &source[at..];
            source[..at] == destination[..to] && name.starts_with("tbm") && name.ends_with(".tmp")
        }
        _ => false,
    }
}

/// #5128 — the `listed` files that a delete pending in either value takes at the
/// boot, with nothing after it that puts a file back, as [`plan`] would drop it;
/// normalized.
pub fn doomed(values: [&[u16]; 2], listed: &[String]) -> Vec<String> {
    (0..values.len())
        .filter_map(|at| plan(values[at], listed, &renamed_onto(values[1 - at])).ok())
        .flat_map(|plan| plan.dropped)
        .map(|named| normalize(&named))
        .collect()
}

/// #5128 — the files whose deletes a rollback sorts out ([`plan_rollback`]):
/// those that were there when the install started, so that the rollback puts them
/// back. Its first half deletes the NEW file, and a program that has that one open
/// in just that moment makes it a delete for the boot, with the old file at the
/// path right after.
///
/// Not a file whose delete was pending already: that is not this install's, and a
/// rollback leaves what it found. One that waits for a replacement is
/// handed on all the same (#5113).
pub fn rollback_files(
    values: [&[u16]; 2],
    listed: &[String],
    older: &[Replacement],
    was_there: impl Fn(&str) -> bool,
) -> Vec<String> {
    let (replaced, doomed) = (replaced_files(older), doomed(values, listed));
    listed
        .iter()
        .filter(|file| {
            let path = normalize(file);
            replaced.contains(&path) || (!doomed.contains(&path) && was_there(file))
        })
        .cloned()
        .collect()
}

/// #5133 — the commit action that takes out what waited for the boot and has
/// nothing left to do once a run over the installed product is through. Its name
/// is also its property's, which `ListInstalledFiles` sets as [`OLDER_ACTION`]'s.
pub const FINISHED_ACTION: &str = "DropFinishedReplacements";

/// Whether there is no such file, for certain: any other answer than "not found"
/// is no.
pub fn is_gone(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// What became of the copy a pending replacement brings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyNow {
    /// It is not there any more: the replacement brings nothing.
    Gone,
    /// The file at the path is the same, byte for byte.
    Same,
    /// It is another file, or that cannot be told.
    Other,
}

/// #5133 — of `older`, which was pending before a run over the installed product,
/// the replacements with nothing left to do: every copy for that file is what is at
/// the path now, or is gone. A held update that has been finished leaves such a one,
/// and its delete would take the file at a boot by which something has removed the
/// copy.
///
/// The file decides, not that the run ended well: one that leaves it alone (the same
/// MSI again) or cannot replace it (held still) leaves the older one at the path,
/// and what is pending is what the product waits for. The run's own replacement is
/// not in `older`. Only Windows Installer's own copies count, and one that is
/// another file, or somebody else's, keeps all of that path's.
pub fn finished(older: &[Replacement], copy: impl Fn(&Replacement) -> CopyNow) -> Vec<Replacement> {
    let of_file = |file: &String, r: &Replacement| normalize(&r.1) == *file;
    let done: Vec<String> = replaced_files(older)
        .into_iter()
        .filter(|file| {
            older
                .iter()
                .filter(|r| of_file(file, r))
                .all(|r| is_installers_copy(&normalize(&r.0), file) && copy(r) != CopyNow::Other)
        })
        .collect();
    older
        .iter()
        .filter(|r| done.contains(&normalize(&r.1)))
        .cloned()
        .collect()
}

/// #5133 — take out every delete of a `listed` file that only a copy of Windows
/// Installer's would make good, where every such copy is `gone`: the boot would
/// delete the file and put none there. `other` is the other value as it is stored,
/// empty when it is not there.
///
/// A delete with no rename after it stays, whatever it names: nothing about it says
/// whose it is, and to delete the file can be what somebody wants. So does one that
/// any other rename follows. The renames stay too: with no source they do nothing at
/// the boot. An upgrade that fails later still finds one, and [`plan_rollback`] then
/// puts its own delete in front of it: the next look takes that delete out as well.
pub fn plan_copy_gone(
    value: &[u16],
    other: &[u16],
    listed: &[String],
    gone: impl Fn(&str) -> bool,
) -> Result<Plan, Malformed> {
    let (ops, elsewhere) = (operations(value)?, operations(other)?);
    let listed: Vec<String> = listed.iter().map(|p| normalize(p)).collect();
    let mut kept: Vec<Operation<'_>> = Vec::with_capacity(ops.len());
    let (mut dropped, mut replaced) = (Vec::new(), Vec::new());
    for (at, &(src, dst)) in ops.iter().enumerate() {
        let path = normalize_units(src);
        if dst.is_empty() && !src.is_empty() && listed.contains(&path) {
            let copies: Vec<String> = ops[at + 1..]
                .iter()
                .chain(&elsewhere)
                .filter(|(_, dst)| !dst.is_empty() && normalize_units(dst) == path)
                .map(|(src, _)| normalize_units(src))
                .collect();
            if !copies.is_empty() {
                let named = String::from_utf16_lossy(src);
                if copies
                    .iter()
                    .all(|copy| is_installers_copy(copy, &path) && gone(copy))
                {
                    dropped.push(named);
                    continue;
                }
                replaced.push(named);
            }
        }
        kept.push((src, dst));
    }
    // The rename a dropped delete waited for stays, here or in the other value.
    let rewritten = match (dropped.is_empty(), kept.is_empty()) {
        (true, _) => None,
        (false, true) => Some(Vec::new()),
        (false, false) => Some(encode(&kept)),
    };
    Ok(Plan {
        dropped,
        replaced,
        moved: Vec::new(),
        left: kept.len(),
        rewritten,
    })
}

/// What [`drop_older`] does with one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Older {
    /// The renames taken out, and whether the next boot deletes the source.
    pub renames: Vec<(Replacement, bool)>,
    /// What [`plan`] then does with the deletes of those files, and what the
    /// value holds once both are applied.
    pub plan: Plan,
}

/// Take out the renames in `older`, which were pending before this install and
/// would put an older file over the one it has just put in place, and then
/// every delete of the same files that no rename still completes ([`plan`]).
/// `other` is the other value as it is stored, empty when it is not there.
///
/// A rename this install made itself is not in `older`, so it stays, with the
/// deletes before it. A rename that is Windows Installer's own becomes a delete
/// of its source: that file is a copy of the old one, and nothing else would
/// ever remove it. Any other source is somebody's file, and is left where it is.
///
/// Only ever for an install that has succeeded: a failed one still needs what was
/// pending. In a run over the installed product only for what [`finished`] names:
/// such a run may leave the file alone, where the pending one is mostly its own
/// product's (not after a failed upgrade held to its end that followed one which
/// ended 3010).
pub fn drop_older(value: &[u16], other: &[u16], older: &[Replacement]) -> Result<Older, Malformed> {
    let ops = operations(value)?;
    let older: Vec<Replacement> = older
        .iter()
        .map(|(src, dst)| (normalize(src), normalize(dst)))
        .collect();
    let pair = |&(src, dst): &Operation<'_>| (normalize_units(src), normalize_units(dst));
    // No more of a kind than there were, and the first of them: a new
    // operation is always added at the end.
    let mut expected = older.clone();
    let stale: Vec<bool> = ops
        .iter()
        .map(|op| {
            let at = expected.iter().position(|e| *e == pair(op));
            at.map(|at| expected.remove(at)).is_some()
        })
        .collect();
    // The files that an operation which stays still takes from where they are.
    let used: Vec<String> = ops
        .iter()
        .zip(&stale)
        .filter(|(_, stale)| !**stale)
        .map(|((src, _), _)| normalize_units(src))
        .collect();
    let mut renames = Vec::new();
    let mut kept: Vec<Operation<'_>> = Vec::with_capacity(ops.len());
    for (op, stale) in ops.iter().zip(&stale) {
        if !stale {
            kept.push(*op);
            continue;
        }
        let (source, destination) = pair(op);
        let discard = is_installers_copy(&source, &destination) && !used.contains(&source);
        if discard {
            kept.push((op.0, &[]));
        }
        let named = (
            String::from_utf16_lossy(op.0),
            String::from_utf16_lossy(op.1),
        );
        renames.push((named, discard));
    }
    let elsewhere: Vec<String> = operations(other)
        .unwrap_or_default()
        .iter()
        .filter(|op| !op.1.is_empty() && !older.contains(&pair(op)))
        .map(|op| normalize_units(op.1))
        .collect();
    let mut plan = plan(&encode(&kept), &replaced_files(&older), &elsewhere)?;
    if plan.rewritten.is_none() && !renames.is_empty() {
        plan.rewritten = Some(if kept.is_empty() {
            Vec::new()
        } else {
            encode(&kept)
        });
    }
    Ok(Older { renames, plan })
}

/// #5131 — whether `name` is, whole, what Windows Installer calls its copy of a file
/// it could not replace: `TBM`, up to four hexadecimal digits and `.tmp`, which is
/// how `GetTempFileNameW` makes a name of a prefix and a number of 16 bits. That is a
/// short (8.3) name already, so the file system gives such a file no second one.
pub fn is_copy_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.strip_prefix("tbm")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|number| {
            (1..=4).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// #5131 — whether a pending operation of either value names a file called `name`,
/// as its source or as its destination. The name alone decides: the folder in front
/// of it can be spelled in more than one way (a short name, a volume's own path), and
/// a file of that name in another folder only keeps this one until the next boot.
/// An error where one of the two cannot be read to its end.
pub fn names_a_file(values: [&[u16]; 2], name: &str) -> Result<bool, Malformed> {
    let name = name.to_lowercase();
    let mut named = false;
    for value in values {
        named |= operations(value)?.into_iter().any(|(src, dst)| {
            [src, dst]
                .map(normalize_units)
                .iter()
                .any(|p| p.contains(&name))
        });
    }
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMLERD: &str = r"C:\Program Files\Roomler\roomlerd.exe";

    /// A value as the registry holds it, from strings with `|` for each null.
    fn value(text: &str) -> Vec<u16> {
        text.replace('|', "\0").encode_utf16().collect()
    }

    fn text(units: &[u16]) -> String {
        String::from_utf16_lossy(units).replace('\0', "|")
    }

    fn listed(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    /// The shape the #4196 lab read after a held per-Machine upgrade (exit
    /// 3010): three operations of another program (a rename, a delete, a
    /// rename that may replace its destination), then the old product's
    /// boot-time delete of roomlerd.exe, then Windows Installer's delete of
    /// its rollback file. Only the fourth goes, and the value shrinks by
    /// exactly its source and two nulls, as it did in the lab (446 to 356
    /// bytes).
    #[test]
    fn a_held_upgrade_loses_only_its_delete_of_the_installed_file() {
        let before = value(concat!(
            r"*1\??\C:\Temp\ren-src.txt|*1\??\C:\Temp\ren-dst.txt|",
            r"*1\??\C:\Temp\del-me.txt||",
            r"*1\??\C:\Temp\rep-src.txt|*1!\??\C:\Temp\rep-dst.txt|",
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Config.Msi\17ad2.rbf|||",
        ));
        let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        assert_eq!(
            plan.dropped,
            vec![r"*1\??\C:\Program Files\Roomler\roomlerd.exe"]
        );
        assert!(plan.replaced.is_empty());
        assert_eq!(plan.left, 4);
        let after = plan.rewritten.unwrap();
        assert_eq!(
            text(&after),
            concat!(
                r"*1\??\C:\Temp\ren-src.txt|*1\??\C:\Temp\ren-dst.txt|",
                r"*1\??\C:\Temp\del-me.txt||",
                r"*1\??\C:\Temp\rep-src.txt|*1!\??\C:\Temp\rep-dst.txt|",
                r"*1\??\C:\Config.Msi\17ad2.rbf|||",
            )
        );
        let source = r"*1\??\C:\Program Files\Roomler\roomlerd.exe";
        assert_eq!(before.len() - after.len(), source.len() + 2);
    }

    /// #5131 — the whole name, as Windows wrote it in five lab runs, and no other.
    #[test]
    fn only_windows_installers_own_name_is_a_copys() {
        for name in ["TBM8FE9.tmp", "TBM3BEE.tmp", "tbm54c2.TMP", "TBM0.tmp"] {
            assert!(is_copy_name(name), "{name}");
        }
        for name in [
            "TBM.tmp",
            "TBM8FE9A.tmp",
            "TBM8FG9.tmp",
            "TBM8FE9.tmp.away",
            "xTBM8FE9.tmp",
            "TBM8FE9.tmp ",
            "TBM8FE9",
            "TBM+FE9.tmp",
            // Another name Windows Installer uses there, for a file it moved away
            // and has a pending delete for.
            "TBD9433.tmp",
            "roomlerd.exe",
            "",
        ] {
            assert!(!is_copy_name(name), "{name}");
        }
    }

    /// #5131 — what a failed upgrade held to its end left on a hosted runner: the
    /// old file twice, by renames, and nothing for the new release's own copy.
    #[test]
    fn a_copy_is_named_as_source_or_destination_in_either_value() {
        let held = value(concat!(
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Program Files\Roomler\TBM93B5.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe|",
            r"*1\??\C:\Program Files\Roomler\TBD9433.tmp||",
            r"*1\??\C:\Program Files\Roomler\TBM954E.tmp|||",
        ));
        let none = [0u16, 0];
        for (name, named) in [
            ("TBM93B5.tmp", true),
            ("tbm954e.TMP", true),
            ("TBM8FE9.tmp", false),
        ] {
            assert_eq!(names_a_file([&held, &none], name), Ok(named), "{name}");
            assert_eq!(names_a_file([&none, &held], name), Ok(named), "{name}");
        }
        // However the folder is spelled, and as the destination too.
        for spelled in [
            r"*1\??\C:\PROGRA~1\Roomler\TBM8FE9.tmp|||",
            r"\??\Volume{0b1c}\Program Files\Roomler\TBM8FE9.tmp|||",
            r"\??\C:\a|*1!\??\C:\Program Files\Roomler\TBM8FE9.tmp||",
        ] {
            let spelled = value(spelled);
            assert_eq!(names_a_file([&spelled, &none], "TBM8FE9.tmp"), Ok(true));
        }
        // One that cannot be read may name it, whatever the other says.
        for broken in [&[][..], &value("a|b|c||")[..], &value("a|b")[..]] {
            assert!(names_a_file([&held, broken], "TBM8FE9.tmp").is_err());
            assert!(names_a_file([broken, &held], "TBM93B5.tmp").is_err());
        }
    }

    /// A file held through the NEW product's copy too: Windows Installer
    /// schedules the new file's rename onto the path after the old product's
    /// delete. The session manager deletes the old file, then renames the
    /// new one into place, which is what the install wants: both stay.
    #[test]
    fn a_delete_that_a_later_rename_follows_stays() {
        let before = value(concat!(
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Program Files\Roomler\RBa1b2.tmp|*1!\??\C:\Program Files\Roomler\roomlerd.exe||",
        ));
        let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        assert!(plan.dropped.is_empty());
        assert_eq!(
            plan.replaced,
            vec![r"*1\??\C:\Program Files\Roomler\roomlerd.exe"]
        );
        assert_eq!(plan.rewritten, None);
        assert_eq!(plan.left, 2);
    }

    /// Which of the two values the session manager runs first is not ours to
    /// know, so a rename onto the file in the other one keeps the delete.
    #[test]
    fn a_rename_onto_the_file_in_the_other_value_keeps_the_delete() {
        let other = value(
            r"\??\C:\Program Files\Roomler\x.tmp|!\??\C:\Program Files\Roomler\roomlerd.exe||",
        );
        let elsewhere = renamed_onto(&other);
        assert_eq!(elsewhere, vec![ROOMLERD.to_lowercase()]);
        let before = value(r"*1\??\C:\Program Files\Roomler\roomlerd.exe|||");
        let plan = plan(&before, &listed(&[ROOMLERD]), &elsewhere).unwrap();
        assert!(plan.dropped.is_empty());
        assert_eq!(plan.replaced.len(), 1);
        assert_eq!(plan.rewritten, None);
    }

    /// A rename before the delete does not put the file back: the delete runs
    /// after it. And a rename FROM the installed path is never touched.
    #[test]
    fn only_a_later_rename_counts_and_renames_are_never_touched() {
        let before = value(concat!(
            r"\??\C:\Program Files\Roomler\old.tmp|!\??\C:\Program Files\Roomler\roomlerd.exe|",
            r"\??\C:\Program Files\Roomler\roomlerd.exe|\??\C:\Quarantine\roomlerd.exe|",
            r"\??\C:\Program Files\Roomler\roomlerd.exe|||",
        ));
        let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        assert_eq!(
            plan.dropped,
            vec![r"\??\C:\Program Files\Roomler\roomlerd.exe"]
        );
        assert_eq!(
            text(&plan.rewritten.unwrap()),
            concat!(
                r"\??\C:\Program Files\Roomler\old.tmp|!\??\C:\Program Files\Roomler\roomlerd.exe|",
                r"\??\C:\Program Files\Roomler\roomlerd.exe|\??\C:\Quarantine\roomlerd.exe||",
            )
        );
    }

    /// The marker, the replace flag, the prefix and the case are spellings of
    /// one path, on every Windows build: with and without `*N`, with no
    /// `\??\`, and in any case.
    #[test]
    fn every_spelling_of_the_installed_file_is_the_installed_file() {
        for spelled in [
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe",
            r"*12\??\C:\Program Files\Roomler\roomlerd.exe",
            r"\??\C:\Program Files\Roomler\roomlerd.exe",
            r"C:\Program Files\Roomler\roomlerd.exe",
            r"*1\??\c:\PROGRAM FILES\roomler\ROOMLERD.EXE",
        ] {
            let before = value(&format!("{spelled}|||"));
            let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
            assert_eq!(plan.dropped, vec![spelled.to_string()], "{spelled}");
            assert_eq!(plan.rewritten, Some(Vec::new()), "{spelled}");
            assert_eq!(plan.left, 0);
        }
        assert_eq!(
            normalize(r"*1!\??\C:\A\B.txt"),
            normalize(r"C:\a\b.TXT"),
            "a replace's destination"
        );
        // `*` with no digits is not the marker.
        assert_eq!(normalize(r"*\??\C:\a"), r"*\??\c:\a");
    }

    /// Equality, never a prefix: a file the install does not list keeps its
    /// delete, whatever it shares with one it does. So does a file in the
    /// install folder that this product no longer installs, such as an old
    /// alias an upgrade removes on purpose.
    #[test]
    fn a_file_the_install_does_not_list_keeps_its_delete() {
        let before = value(concat!(
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe2||",
            r"*1\??\C:\Program Files\Roomler\roomlerd.ex||",
            r"*1\??\C:\Program Files\Roomler\old-alias.exe||",
            r"*1\??\C:\Program Files\Roomler||",
            r"*1\??\D:\Roomler\roomlerd.exe|||",
        ));
        let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        assert!(plan.dropped.is_empty() && plan.replaced.is_empty());
        assert_eq!(plan.rewritten, None);
        assert_eq!(plan.left, 5);
    }

    /// A delete left by an earlier run with no restart since (an upgrade that
    /// ended 3010, an uninstall) goes too: it would take this install's file
    /// all the same. Every listed file, every one of its deletes.
    #[test]
    fn every_delete_of_a_listed_file_goes_stale_ones_too() {
        let before = value(concat!(
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Temp\other.txt||",
            r"*1\??\C:\Program Files\Roomler\roomler.exe||",
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe|||",
        ));
        let files = listed(&[ROOMLERD, r"C:\Program Files\Roomler\roomler.exe"]);
        let plan = plan(&before, &files, &[]).unwrap();
        assert_eq!(plan.dropped.len(), 3);
        assert_eq!(plan.left, 1);
        assert_eq!(
            text(&plan.rewritten.unwrap()),
            r"*1\??\C:\Temp\other.txt|||"
        );
    }

    /// Nothing listed, nothing dropped, even with the file's delete pending.
    #[test]
    fn an_empty_list_changes_nothing() {
        let before = value(r"*1\??\C:\Program Files\Roomler\roomlerd.exe|||");
        let plan = plan(&before, &[], &[]).unwrap();
        assert_eq!(plan.rewritten, None);
        assert_eq!(plan.left, 1);
    }

    /// A value that does not pair up is left as it is: an odd count of
    /// strings, or no closing nulls. An empty list holds no operation.
    #[test]
    fn a_value_that_does_not_pair_up_is_left_alone() {
        let files = listed(&[ROOMLERD]);
        for (raw, why) in [
            (
                r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
                Malformed::Unpaired,
            ),
            (r"a|b|c||", Malformed::Unpaired),
            (
                r"*1\??\C:\Program Files\Roomler\roomlerd.exe|",
                Malformed::Unterminated,
            ),
            ("", Malformed::Unterminated),
            ("|", Malformed::Unterminated),
        ] {
            assert_eq!(plan(&value(raw), &files, &[]), Err(why), "{raw:?}");
        }
        assert_eq!(operations(&value("||")), Ok(Vec::new()));
        assert!(renamed_onto(&value("a|b|c||")).is_empty());
    }

    /// A kept string is copied as units, never decoded and encoded again: an
    /// unpaired surrogate, which no `String` holds, comes back as it was.
    #[test]
    fn a_kept_string_survives_unit_for_unit() {
        let mut before: Vec<u16> = r"\??\C:\Temp\odd".encode_utf16().collect();
        before.push(0xD800);
        before.extend([0, 0]);
        before.extend(r"\??\C:\Program Files\Roomler\roomlerd.exe".encode_utf16());
        before.extend([0, 0, 0]);
        let plan = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        let mut want: Vec<u16> = r"\??\C:\Temp\odd".encode_utf16().collect();
        want.push(0xD800);
        want.extend([0, 0, 0]);
        assert_eq!(plan.rewritten, Some(want));
    }

    /// Rebuilt from all of its operations, a value is itself, empty strings
    /// and stray trailing nulls included.
    #[test]
    fn a_value_rebuilt_from_its_operations_is_itself() {
        for raw in [
            "||",
            r"a|b||",
            r"a||c|d||",
            r"a|||||",
            r"*1\??\C:\x||*1\??\C:\y|*1!\??\C:\z||",
        ] {
            let v = value(raw);
            assert_eq!(encode(&operations(&v).unwrap()), v, "{raw:?}");
        }
    }

    #[test]
    fn a_file_name_column_gives_its_long_name() {
        assert_eq!(long_name("ROOMLE~1.EXE|roomlerd.exe"), "roomlerd.exe");
        assert_eq!(long_name("wintun.dll"), "wintun.dll");
        assert_eq!(
            file_path(r"C:\Program Files\Roomler\", "roomlerd.exe"),
            ROOMLERD
        );
        assert_eq!(
            file_path(r"C:\Program Files\Roomler", "roomlerd.exe"),
            ROOMLERD
        );
    }

    /// msi.h: ABSENT 2, LOCAL 3, SOURCE 4, UNKNOWN -1.
    #[test]
    fn a_component_stays_local_when_it_is_installed_or_left_installed() {
        assert!(stays_local(2, LOCAL), "an upgrade's new component");
        assert!(stays_local(LOCAL, LOCAL), "a reinstall");
        assert!(
            stays_local(LOCAL, UNKNOWN),
            "a maintenance run that leaves it"
        );
        assert!(!stays_local(LOCAL, 2), "removed");
        assert!(!stays_local(2, UNKNOWN), "absent and left absent");
        assert!(!stays_local(UNKNOWN, UNKNOWN));
        assert!(!stays_local(LOCAL, 4), "run from source");
    }

    #[test]
    fn the_listed_paths_round_trip() {
        let paths = listed(&[ROOMLERD, r"C:\Program Files\Roomler\wintun.dll"]);
        assert_eq!(split_list(&join_list(&paths)), paths);
        assert!(split_list("").is_empty());
        assert_eq!(split_list("|a||b|"), listed(&["a", "b"]));
    }

    /// What installer-smoke read after a rollback under a hold that outlasted
    /// it (run 51197453398, #5113), with roomlerd.exe of an equal version. The
    /// last two are the pair: the path deleted, and the old product's file
    /// renamed onto it.
    const HELD_ROLLBACK: &str = concat!(
        r"*1\??\C:\Program Files\Roomler\TBDB97D.tmp||",
        r"*1\??\C:\Program Files\Roomler\TBDF4A3.tmp||",
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\TBMFB3D.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
    );

    /// The same with a newer roomlerd.exe: the pair twice.
    const HELD_ROLLBACK_NEWER: &str = concat!(
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\TBM1633.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe|",
        r"*1\??\C:\Program Files\Roomler\TBD1672.tmp||",
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\TBM16B3.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
    );

    /// `text` with more operations after it, as `MoveFileEx` adds them.
    fn and_then(text: &str, more: &str) -> Vec<u16> {
        value(&format!("{}{more}", text.strip_suffix('|').unwrap()))
    }

    /// What an install does with a value: `before` is what it holds when the
    /// install starts, `after` once the new files are in place. The spare runs
    /// first, as the MSI schedules it, and then the commit action.
    fn once_it_succeeded(before: &[u16], after: &[u16]) -> String {
        let files = listed(&[ROOMLERD]);
        let older = split_replacements(&join_replacements(&replacements_of(before, &files)));
        let spared = plan(after, &files, &[]).unwrap().rewritten;
        let spared = spared.unwrap_or_else(|| after.to_vec());
        let done = drop_older(&spared, &[], &older).unwrap();
        text(&done.plan.rewritten.unwrap_or(spared))
    }

    /// #5113, the defect: an upgrade that succeeds after such a rollback leaves
    /// nothing for roomlerd.exe. The spare alone keeps the pair, because the
    /// rename completes the delete, and the boot then put the older file over
    /// the new one. The older copy goes at the boot, in the rename's place.
    #[test]
    fn a_replacement_from_before_the_install_goes_once_it_succeeded() {
        let before = value(HELD_ROLLBACK);
        let spare = plan(&before, &listed(&[ROOMLERD]), &[]).unwrap();
        assert_eq!((spare.rewritten, spare.replaced.len()), (None, 1));
        assert_eq!(
            once_it_succeeded(&before, &before),
            concat!(
                r"*1\??\C:\Program Files\Roomler\TBDB97D.tmp||",
                r"*1\??\C:\Program Files\Roomler\TBDF4A3.tmp||",
                r"*1\??\C:\Program Files\Roomler\TBMFB3D.tmp|||",
            )
        );
        let before = value(HELD_ROLLBACK_NEWER);
        assert_eq!(
            once_it_succeeded(&before, &before),
            concat!(
                r"*1\??\C:\Program Files\Roomler\TBM1633.tmp||",
                r"*1\??\C:\Program Files\Roomler\TBD1672.tmp||",
                r"*1\??\C:\Program Files\Roomler\TBM16B3.tmp|||",
            )
        );
    }

    /// The control: what this install has to put in place at the boot itself
    /// (exit 3010) stays, with the deletes before it, whether or not an older
    /// one was there.
    #[test]
    fn this_installs_own_replacement_stays() {
        let own = concat!(
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
            r"*1\??\C:\Program Files\Roomler\TBM2A2A.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        );
        let none = value("||");
        assert_eq!(once_it_succeeded(&none, &value(own)), own);

        let after = and_then(HELD_ROLLBACK, own);
        assert_eq!(
            once_it_succeeded(&value(HELD_ROLLBACK), &after),
            format!(
                "{}{own}",
                concat!(
                    r"*1\??\C:\Program Files\Roomler\TBDB97D.tmp||",
                    r"*1\??\C:\Program Files\Roomler\TBDF4A3.tmp||",
                    r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
                    r"*1\??\C:\Program Files\Roomler\TBMFB3D.tmp||",
                )
            )
        );
        // For the next upgrade it is the older one, and goes.
        assert_eq!(
            once_it_succeeded(&value(own), &value(own)),
            r"*1\??\C:\Program Files\Roomler\TBM2A2A.tmp|||"
        );
    }

    /// Held, and of an equal version: the file at the path stays, the old
    /// product's removal has added its delete, and the spare takes that one
    /// alone. The older pair goes too, so nothing is left for the path.
    #[test]
    fn a_held_upgrade_of_an_equal_version_loses_both() {
        let after = and_then(
            HELD_ROLLBACK,
            r"*1\??\C:\Program Files\Roomler\roomlerd.exe|||",
        );
        let left = once_it_succeeded(&value(HELD_ROLLBACK), &after);
        assert!(!left.contains("roomlerd.exe"), "{left}");
        assert!(left.contains(r"TBMFB3D.tmp||"), "{left}");
    }

    /// A pending delete of roomlerd.exe, as one more operation of a list.
    const DELETE: &str = r"*1\??\C:\Program Files\Roomler\roomlerd.exe||";

    /// What an upgrade that worked under a hold leaves (exit 3010), as
    /// installer-smoke read it: the old product's delete, the copy's, and the
    /// rename of the installed product's own file.
    const OWN_PENDING: &str = concat!(
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        r"*1\??\C:\Program Files\Roomler\TBM54C2.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
    );

    /// Windows Installer's undo of one delete (`FileUndoRebootReplace`): the
    /// first of that path goes, whoever left it.
    fn undo_a_delete(before: &str) -> String {
        let before = value(before);
        let mut ops = operations(&before).unwrap();
        let first = ops
            .iter()
            .position(|(src, dst)| dst.is_empty() && normalize_units(src) == normalize(ROOMLERD));
        ops.remove(first.expect("a delete to take back"));
        text(&encode(&ops))
    }

    /// What the rollback's action leaves of a value, given the replacements
    /// that were pending before the install.
    fn in_the_rollback(pending: &str, before: &str) -> String {
        let files = replaced_files(&replacements_of(&value(before), &listed(&[ROOMLERD])));
        assert_eq!(files, vec![ROOMLERD.to_lowercase()]);
        let held = value(pending);
        let done = plan_rollback(&held, &files, &[]).unwrap().rewritten;
        // A second run finds nothing to do.
        let left = done.unwrap_or(held);
        assert_eq!(plan_rollback(&left, &files, &[]).unwrap().rewritten, None);
        text(&left)
    }

    /// The name of the file that is roomlerd.exe after the boot, as
    /// `MoveFileEx` documents the operations: in order, and a rename onto a
    /// file that is there only with the `!`. `None` for no file.
    fn after_the_boot(pending: &str) -> Option<String> {
        let path = normalize(ROOMLERD);
        let mut at = Some("roomlerd.exe".to_string());
        for (src, dst) in operations(&value(pending)).unwrap() {
            let (src, may_replace) = (normalize_units(src), text(dst).contains('!'));
            if dst.is_empty() {
                at = at.filter(|_| src != path);
            } else if normalize_units(dst) == path && (at.is_none() || may_replace) {
                at = Some(src.rsplit('\\').next().unwrap().to_string());
            }
        }
        at
    }

    /// Two failures in a row. In a rollback Windows Installer takes the FIRST
    /// delete of the path back, which is the older pair's; its own, the last,
    /// would stay with nothing after it, and the boot would leave no
    /// roomlerd.exe. The rollback's action puts its own in front, so the undo
    /// takes that one, and the pair is as it was before the install.
    #[test]
    fn a_failed_upgrade_leaves_the_older_replacement_as_it_was() {
        for older in [HELD_ROLLBACK, HELD_ROLLBACK_NEWER, OWN_PENDING] {
            let held = text(&and_then(older, &format!("{DELETE}|")));
            assert_eq!(after_the_boot(&held), None, "the defect: {held}");
            assert_eq!(after_the_boot(&undo_a_delete(&held)), None);

            let ran = in_the_rollback(&held, older);
            assert_eq!(undo_a_delete(&ran), older);
            // And it does no harm where the undo has nothing to take back.
            assert_eq!(after_the_boot(&ran), after_the_boot(older));
        }
    }

    /// An upgrade ended 3010, and before a restart the next one fails, its hold
    /// ended early, and so does the retry. Each undo takes one delete. The
    /// installed product's own file is still the one that comes at the boot.
    #[test]
    fn two_failures_after_a_3010_keep_the_products_own_file() {
        assert_eq!(after_the_boot(OWN_PENDING).as_deref(), Some("tbm54c2.tmp"));
        let mut pending = OWN_PENDING.to_string();
        for _ in 0..2 {
            let held = text(&and_then(&pending, &format!("{DELETE}|")));
            pending = undo_a_delete(&in_the_rollback(&held, &pending));
        }
        assert_eq!(pending, OWN_PENDING);

        // Dropping its own instead, each failure cost the pair one of its
        // deletes. The rename left alone does nothing, and the boot would leave
        // the file from before the installed product's.
        let dropped = undo_a_delete(&undo_a_delete(OWN_PENDING));
        assert_eq!(after_the_boot(&dropped).as_deref(), Some("roomlerd.exe"));
    }

    /// The same with one failure whose hold ends after the new file's copy: the
    /// removal and the copy have each added a delete, and the copy's undo, which
    /// comes before the action, has already taken one of the pair's. Where that
    /// was its only one the rename stands alone, and one of the install's own
    /// becomes its delete.
    #[test]
    fn a_rename_that_lost_its_delete_to_the_undo_gets_one_back() {
        let one_delete = OWN_PENDING.strip_prefix(DELETE).unwrap();
        for older in [OWN_PENDING, one_delete] {
            let held = text(&and_then(older, &format!("{DELETE}{DELETE}|")));
            let after_the_copys_undo = undo_a_delete(&held);
            assert_eq!(after_the_boot(&after_the_copys_undo), None);
            let ran = in_the_rollback(&after_the_copys_undo, older);
            assert_eq!(undo_a_delete(&ran), older);
            assert_eq!(after_the_boot(older).as_deref(), Some("tbm54c2.tmp"));
        }
    }

    /// With nothing older for the path in this value the action drops the
    /// delete, as the spare does; one that the other value completes stays. A
    /// rename that is somebody else's and has no delete does nothing at the
    /// boot, and is not given one.
    #[test]
    fn only_an_older_replacement_gets_a_delete_in_front() {
        let files = listed(&[ROOMLERD]);
        let lone = value(&format!("{DELETE}|"));
        let ran = plan_rollback(&lone, &files, &[]).unwrap();
        assert_eq!((ran.dropped.len(), ran.moved.len()), (1, 0));
        assert_eq!(ran.rewritten, Some(Vec::new()));
        let elsewhere = [normalize(ROOMLERD)];
        let ran = plan_rollback(&lone, &files, &elsewhere).unwrap();
        assert_eq!((ran.replaced.len(), ran.rewritten), (1, None));

        let theirs = r"\??\D:\Staging\new.exe|\??\C:\Program Files\Roomler\roomlerd.exe||";
        let ran = plan_rollback(&and_then(theirs, &format!("{DELETE}|")), &files, &[]).unwrap();
        assert_eq!((ran.dropped.len(), ran.moved.len()), (1, 0));
        assert_eq!(text(&ran.rewritten.unwrap()), theirs);
    }

    /// A move changes the place of one delete and nothing else: other programs'
    /// operations keep their order and their strings, and another file's delete
    /// is sorted out by itself.
    #[test]
    fn a_moved_delete_passes_only_the_older_replacement_and_what_follows_it() {
        let cli = r"*1\??\C:\Program Files\Roomler\roomler.exe||";
        let theirs = r"\??\C:\Temp\a.txt|!\??\C:\Temp\b.txt|";
        let pair = r"*1\??\C:\Program Files\Roomler\roomlerd.exe||*1\??\C:\Program Files\Roomler\TBM1.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe|";
        let own = r"\??\c:\program files\roomler\ROOMLERD.exe||";
        let files = listed(&[ROOMLERD, r"C:\Program Files\Roomler\roomler.exe"]);
        let before = value(&format!("{theirs}{pair}{theirs}{cli}{own}|"));
        let ran = plan_rollback(&before, &files, &[]).unwrap();
        assert_eq!(
            (ran.dropped.len(), ran.moved.len(), ran.replaced.len()),
            (1, 1, 1)
        );
        assert_eq!(ran.left, 5);
        assert_eq!(
            text(&ran.rewritten.unwrap()),
            format!("{theirs}{own}{pair}{theirs}|")
        );
        // The spare of an install that goes on drops both.
        let ran = plan(&before, &files, &[]).unwrap();
        assert_eq!((ran.dropped.len(), ran.moved.len()), (2, 0));
    }

    /// #5128: the undo of the new files deletes roomlerd.exe while a program has it
    /// open, nothing else was held, and the old file is back at the path right after.
    /// The rollback's action runs between the two and takes the delete out; without
    /// it the boot leaves no file.
    #[test]
    fn a_delete_of_the_new_file_in_the_rollback_does_not_outlive_it() {
        let copy = r"*1\??\C:\Program Files\Roomler\TBD1672.tmp||";
        let in_the_slot = format!("{copy}{DELETE}|");
        assert_eq!(after_the_boot(&in_the_slot), None);
        let files = rollback_files([&[], &[]], &listed(&[ROOMLERD]), &[], |_| true);
        assert_eq!(files, vec![ROOMLERD]);
        let done = plan_rollback(&value(&in_the_slot), &files, &[]).unwrap();
        assert_eq!(done.dropped.len(), 1);
        assert_eq!(text(&done.rewritten.unwrap()), format!("{copy}|"));
        // Held through the undo of the removal as well: Windows Installer's own pair
        // comes after the action, and stays.
        let held = and_then(&format!("{copy}|"), HELD_ROLLBACK);
        assert_eq!(plan_rollback(&held, &files, &[]).unwrap().rewritten, None);
        assert_eq!(after_the_boot(&text(&held)).as_deref(), Some("tbmfb3d.tmp"));
    }

    /// #5128: what a rollback sorts out. A file that was not there before the
    /// install goes with its rollback, so its delete is wanted; and a delete that was
    /// pending already is not this install's, unless a replacement completes it.
    #[test]
    fn a_rollback_sorts_out_only_the_files_it_puts_back() {
        let wintun = r"C:\Program Files\Roomler\wintun.dll";
        let new = r"C:\Program Files\Roomler\new-in-this-release.dll";
        let files = listed(&[ROOMLERD, wintun, new]);
        let there = |file: &str| file != new;
        let of = |first: &str, second: &str| {
            let (first, second) = (value(first), value(second));
            let values = [&first[..], &second[..]];
            let older = values.map(|v| replacements_of(v, &files)).concat();
            rollback_files(values, &files, &older, there)
        };
        assert_eq!(of("", ""), listed(&[ROOMLERD, wintun]));
        // The first install: none of them is there.
        assert!(rollback_files([&[], &[]], &files, &[], |_| false).is_empty());
        let lone = format!("{DELETE}|");
        for (first, second) in [(&lone[..], ""), ("", &lone[..])] {
            assert_eq!(of(first, second), listed(&[wintun]), "{first}{second}");
        }
        // An older pair in one value, and in both.
        assert_eq!(of(HELD_ROLLBACK, ""), listed(&[ROOMLERD, wintun]));
        assert_eq!(of(&lone, HELD_ROLLBACK), listed(&[ROOMLERD, wintun]));
    }

    /// What a run over the installed product leaves of a value, by what it finds
    /// each older copy to be; the spare runs first, as in every run.
    fn once_it_was_run_again(before: &str, after: &str, copy: impl Fn(&str) -> CopyNow) -> String {
        let (files, after) = (listed(&[ROOMLERD]), value(after));
        let older = replacements_of(&value(before), &files);
        let spared = plan(&after, &files, &[])
            .unwrap()
            .rewritten
            .unwrap_or(after);
        let finished = finished(&older, |(src, _)| copy(&normalize(src)));
        let done = drop_older(&spared, &[], &finished).unwrap();
        text(&done.plan.rewritten.unwrap_or(spared))
    }

    /// #5133: a held update that has been finished. The file at the path is the copy
    /// that waited, so both of its deletes go, and the boot only removes that copy,
    /// also where somebody has removed it before.
    #[test]
    fn a_finished_update_leaves_no_delete_of_the_file_it_finished() {
        let copy = r"*1\??\C:\Program Files\Roomler\TBM54C2.tmp|||";
        for now in [CopyNow::Same, CopyNow::Gone] {
            let left = once_it_was_run_again(OWN_PENDING, OWN_PENDING, |_| now);
            assert_eq!(left, copy, "{now:?}");
        }
    }

    /// Nothing changes where the file at the path is not what waits: the same MSI
    /// again, which replaces nothing, and a finishing run over a file held still. A
    /// path with two copies keeps both while one of them is another file.
    #[test]
    fn a_run_that_put_nothing_there_leaves_what_waits() {
        let left = once_it_was_run_again(OWN_PENDING, OWN_PENDING, |_| CopyNow::Other);
        assert_eq!(left, OWN_PENDING);
        let two = |src: &str| match src.ends_with("tbm16b3.tmp") {
            true => CopyNow::Same,
            false => CopyNow::Other,
        };
        let left = once_it_was_run_again(HELD_ROLLBACK_NEWER, HELD_ROLLBACK_NEWER, two);
        assert_eq!(left, HELD_ROLLBACK_NEWER);
        // Somebody else's rename onto the file is not ours to finish.
        let theirs = r"\??\C:\Theirs\new.exe|!\??\C:\Program Files\Roomler\roomlerd.exe||";
        assert_eq!(
            once_it_was_run_again(theirs, theirs, |_| CopyNow::Same),
            theirs
        );
    }

    /// A repair over a held file leaves a pair of its own, which was not there when
    /// it started: it stays, whatever its copy is, and with an older one that is
    /// finished in front of it, it still does.
    #[test]
    fn a_repairs_own_replacement_stays() {
        let left = once_it_was_run_again("", HELD_ROLLBACK, |_| CopyNow::Same);
        assert_eq!(left, HELD_ROLLBACK);
        let both = text(&and_then(OWN_PENDING, HELD_ROLLBACK));
        let left = once_it_was_run_again(OWN_PENDING, &both, |_| CopyNow::Same);
        assert_eq!(after_the_boot(&left).as_deref(), Some("tbmfb3d.tmp"));
        assert!(!left.contains(r"TBM54C2.tmp|*1"), "{left}");
    }

    /// #5133: a copy that waits for the boot is removed. Each delete that only it
    /// would make good goes, in both values, and the boot leaves the file.
    #[test]
    fn a_delete_goes_with_the_copy_that_was_to_follow_it() {
        let files = listed(&[ROOMLERD]);
        for pending in [OWN_PENDING, HELD_ROLLBACK, HELD_ROLLBACK_NEWER] {
            let before = value(pending);
            let there = plan_copy_gone(&before, &[0, 0], &files, |_| false).unwrap();
            assert_eq!((there.rewritten, there.dropped.len()), (None, 0));
            assert!(!there.replaced.is_empty());
            let gone = plan_copy_gone(&before, &[0, 0], &files, |_| true).unwrap();
            let left = text(&gone.rewritten.unwrap());
            assert_eq!(
                gone.left,
                operations(&before).unwrap().len() - gone.dropped.len()
            );
            assert!(doomed([&value(&left), &[]], &files).is_empty(), "{left}");
            assert!(
                gone.dropped
                    .iter()
                    .all(|d| normalize(d) == normalize(ROOMLERD))
            );
            // Nothing else went: the renames, and the copies' own deletes.
            assert_eq!(left.matches("TB").count(), pending.matches("TB").count());
            // A second look finds nothing to do.
            assert_eq!(
                plan_copy_gone(&value(&left), &[0, 0], &files, |_| true)
                    .unwrap()
                    .rewritten,
                None
            );
        }
        // Two pairs, and the first one's copy is still there: it is what comes.
        let first = |copy: &str| copy.ends_with("tbm16b3.tmp");
        let half = plan_copy_gone(&value(HELD_ROLLBACK_NEWER), &[0, 0], &files, first).unwrap();
        let left = text(&half.rewritten.unwrap());
        assert_eq!(after_the_boot(&left).as_deref(), Some("tbm1633.tmp"));
        // The rename in the other value.
        let (one, two) = (
            value(&format!("{DELETE}|")),
            value(
                r"\??\C:\Program Files\Roomler\TBM1.tmp|\??\C:\Program Files\Roomler\roomlerd.exe||",
            ),
        );
        assert_eq!(
            plan_copy_gone(&one, &two, &files, |_| true)
                .unwrap()
                .rewritten,
            Some(Vec::new())
        );
        assert_eq!(
            plan_copy_gone(&one, &two, &files, |_| false)
                .unwrap()
                .rewritten,
            None
        );
    }

    /// Only that. A delete that nothing follows says nothing about whose it is, and
    /// one before somebody else's rename is theirs. No other file's is looked at,
    /// and a value that cannot be read is not written, nor is the one beside it.
    #[test]
    fn a_delete_that_no_copy_of_windows_installers_follows_stays() {
        let files = listed(&[ROOMLERD]);
        let gone = |pending: &str| plan_copy_gone(&value(pending), &[0, 0], &files, |_| true);
        let onto = r"\??\C:\Program Files\Roomler\roomlerd.exe";
        for theirs in [
            format!("{DELETE}|"),
            // In front of the delete, so not what follows it.
            format!(r"\??\C:\Program Files\Roomler\TBM1.tmp|{onto}|{DELETE}|"),
            format!(r"{DELETE}\??\C:\Theirs\TBM1.tmp|{onto}||"),
            format!(r"{DELETE}\??\C:\Program Files\Roomler\new.exe|!{onto}||"),
            // Both kinds: theirs may still come.
            format!(
                r"{DELETE}\??\C:\Program Files\Roomler\TBM1.tmp|{onto}|\??\C:\Theirs\x|{onto}||"
            ),
            // Another program's file, with a copy of its own.
            r"\??\C:\Other\a.exe||\??\C:\Other\TBM1.tmp|\??\C:\Other\a.exe||".to_string(),
        ] {
            let plan = gone(&theirs).unwrap();
            assert_eq!((plan.rewritten, plan.dropped.len()), (None, 0), "{theirs}");
        }

        assert_eq!(gone("a|b|c||"), Err(Malformed::Unpaired));
        let pair = value(HELD_ROLLBACK);
        assert_eq!(
            plan_copy_gone(&pair, &value("a|b"), &files, |_| true),
            Err(Malformed::Unterminated)
        );
    }

    /// Every way a value cannot be read is an error here too, never a write.
    #[test]
    fn a_value_that_does_not_pair_up_is_left_alone_in_a_rollback() {
        let files = listed(&[ROOMLERD]);
        for raw in ["", "|", "a|b|c||", DELETE] {
            assert!(plan_rollback(&value(raw), &files, &[]).is_err(), "{raw:?}");
        }
    }

    /// The spellings of one path: no `*1`, the `!` of a destination that may
    /// be replaced, another case. And a rename whose source is not Windows
    /// Installer's own copy goes as well, but the file is somebody's: it is
    /// not deleted.
    #[test]
    fn an_older_replacement_goes_in_every_spelling_and_only_our_copy_with_it() {
        for (source, deleted) in [
            (r"\??\C:\Program Files\Roomler\TBM1.tmp", true),
            (r"*1\??\c:\PROGRAM FILES\roomler\tbm1.TMP", true),
            (r"\??\C:\Program Files\Roomler\new.exe", false),
            (r"\??\C:\Program Files\Roomler\sub\TBM1.tmp", false),
            (r"\??\D:\Staging\TBM1.tmp", false),
            ("TBM1.tmp", false),
        ] {
            for destination in [
                r"!\??\C:\Program Files\Roomler\roomlerd.exe",
                r"*1!\??\C:\Program Files\Roomler\ROOMLERD.EXE",
                r"\??\C:\Program Files\Roomler\roomlerd.exe",
            ] {
                let before = value(&format!("{source}|{destination}||"));
                let left = once_it_succeeded(&before, &before);
                let want = if deleted {
                    format!("{source}|||")
                } else {
                    String::new()
                };
                assert_eq!(left, want, "{source} -> {destination}");
            }
        }
    }

    /// No other rename is an older replacement: one onto a file the install
    /// does not list, one that takes the installed file away, another
    /// program's. They stay byte for byte.
    #[test]
    fn a_rename_that_is_not_onto_an_installed_file_stays() {
        let before = value(concat!(
            r"\??\C:\Program Files\Roomler\TBM1.tmp|\??\C:\Program Files\Roomler\roomlerd.exe2|",
            r"\??\C:\Program Files\Roomler\roomlerd.exe|\??\C:\Quarantine\roomlerd.exe|",
            r"*1\??\C:\Temp\rep-src.txt|*1!\??\C:\Temp\rep-dst.txt||",
        ));
        assert!(replacements_of(&before, &listed(&[ROOMLERD])).is_empty());
        assert_eq!(once_it_succeeded(&before, &before), text(&before));
        assert!(replacements_of(&value("a|b|c||"), &listed(&["b"])).is_empty());
    }

    /// An older replacement in either value goes, and one in the other value
    /// does not keep a delete here. This install's own does, in either.
    #[test]
    fn both_values_are_one_list_for_an_older_replacement() {
        let delete = value(r"*1\??\C:\Program Files\Roomler\roomlerd.exe|||");
        let rename = value(
            r"*1\??\C:\Program Files\Roomler\TBM1.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        );
        let older = replacements_of(&rename, &listed(&[ROOMLERD]));
        let first = drop_older(&delete, &rename, &older).unwrap();
        assert_eq!(first.renames, Vec::new());
        assert_eq!(first.plan.rewritten, Some(Vec::new()));
        let second = drop_older(&rename, &[], &older).unwrap();
        assert_eq!(second.renames.len(), 1);
        assert_eq!(
            text(&second.plan.rewritten.unwrap()),
            r"*1\??\C:\Program Files\Roomler\TBM1.tmp|||"
        );

        let own = value(
            r"*1\??\C:\Program Files\Roomler\TBM2.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||",
        );
        let kept = drop_older(&delete, &own, &older).unwrap();
        assert_eq!(kept.plan.rewritten, None);
        assert_eq!(kept.plan.replaced.len(), 1);
    }

    /// The older copy was removed by hand, and Windows Installer gave its name
    /// to this install's own: one rename goes, the first, and its source is not
    /// deleted, because the one that stays still needs it.
    #[test]
    fn no_more_goes_than_was_there_before() {
        let rename =
            r"\??\C:\Program Files\Roomler\TBM1.tmp|\??\C:\Program Files\Roomler\roomlerd.exe||";
        let after = and_then(rename, rename);
        assert_eq!(once_it_succeeded(&value(rename), &after), rename);
    }

    #[test]
    fn the_older_replacements_round_trip() {
        let older = replacements_of(&value(HELD_ROLLBACK_NEWER), &listed(&[ROOMLERD]));
        assert_eq!(older.len(), 2);
        assert!(older[1].0.ends_with("TBM16B3.tmp"));
        assert_eq!(split_replacements(&join_replacements(&older)), older);
        assert!(split_replacements("").is_empty());
        assert!(split_replacements("a|b|c").is_empty(), "not pairs");
    }

    /// #5133 — the rename of a lost copy stays, and a failed upgrade's own delete goes
    /// in front of it, because the plan does not know which files are there. That is
    /// again a delete whose copy is gone, so the host's next look takes it out.
    #[test]
    fn a_delete_put_in_front_of_a_lost_copy_goes_at_the_next_look() {
        let file = r"C:\Program Files\Roomler\roomlerd.exe";
        let copy = r"*1\??\C:\Program Files\Roomler\TBM54C2.tmp";
        let (own, onto) = (format!(r"\??\{file}"), format!(r"*1\??\{file}"));
        let wide = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        let (copy, own, onto) = (wide(copy), wide(&own), wide(&onto));
        let value = encode(&[(&copy[..], &onto[..]), (&own[..], &[][..])]);
        let listed = [file.to_string()];
        let rolled_back = plan_rollback(&value, &listed, &[]).unwrap();
        assert_eq!(rolled_back.moved.len(), 1);
        let left = rolled_back.rewritten.unwrap();
        let looked = plan_copy_gone(&left, &[0, 0], &listed, |_| true).unwrap();
        assert_eq!(looked.dropped.len(), 1);
        assert_eq!(
            looked.rewritten.unwrap(),
            encode(&[(&copy[..], &onto[..])]),
            "the rename alone, which does nothing"
        );
    }

    /// The MSI's tables name this module's entry points: a typo on either
    /// side would make the action fail to load (error 1723, ignored) and
    /// spare nothing, which shows only on a held upgrade.
    #[test]
    fn the_per_machine_msi_schedules_what_this_module_names() {
        let wxs = include_str!("../../../agents/roomlerd/wix-perMachine/main.wxs");
        let declared = |id: &str| declared(wxs, id);
        // The older replacements go in the commit script, which runs only once
        // the install has succeeded: a failed one still needs them.
        for (id, entry, execute) in [
            (LIST_ACTION, LIST_ACTION, "immediate"),
            (SPARE_ACTION, SPARE_ACTION, "deferred"),
            (SPARE_ROLLBACK_ACTION, SPARE_ROLLBACK_ACTION, "rollback"),
            (OLDER_ACTION, OLDER_ACTION, "commit"),
            (FINISHED_ACTION, FINISHED_ACTION, "commit"),
        ] {
            let ca = declared(id);
            assert!(ca.contains("BinaryKey='RoomlerMsiCa'"), "{ca}");
            assert!(ca.contains(&format!("DllEntry='{entry}'")), "{ca}");
            assert!(ca.contains(&format!("Execute='{execute}'")), "{ca}");
            // Never fatal: a failing action would stop this device's updates.
            assert!(ca.contains("Return='ignore'"), "{ca}");
        }
        // HKLM's Session Manager key: LocalSystem's to write.
        for id in [
            SPARE_ACTION,
            SPARE_ROLLBACK_ACTION,
            OLDER_ACTION,
            FINISHED_ACTION,
        ] {
            assert!(declared(id).contains("Impersonate='no'"), "{id}");
        }

        let scheduled = |action: &str, after: &str| scheduled(wxs, action, after);
        // The list once the component states are final; the spare once the
        // new files are in place, so after the old product's removal and
        // after Windows Installer scheduled whatever it could not do now.
        // Never on an uninstall, whose deletes are wanted.
        assert_eq!(
            scheduled(LIST_ACTION, "InstallValidate"),
            r#"NOT (REMOVE="ALL")"#
        );
        assert_eq!(
            scheduled(SPARE_ACTION, "InstallFiles"),
            r#"NOT (REMOVE="ALL")"#
        );
        assert!(SPARE_ACTION > "RegisterService" && SPARE_ACTION > "CleanupLegacyPerUser");
        // #5113: only where the list found an older replacement, whose property
        // has the action's name. In a maintenance run, which may leave the file
        // alone and whose pending one is its own product's, the action that asks
        // the file (#5133). Never both in one run.
        assert_eq!(
            scheduled(OLDER_ACTION, SPARE_ACTION),
            format!(r#"{OLDER_ACTION} AND NOT Installed AND NOT (REMOVE="ALL")"#)
        );
        assert_eq!(
            scheduled(FINISHED_ACTION, OLDER_ACTION),
            format!(r#"{FINISHED_ACTION} AND Installed AND NOT (REMOVE="ALL")"#)
        );
        // A rollback plays the script backwards: right after the old product's
        // removal, it runs before that removal's own undo.
        assert_eq!(
            scheduled(SPARE_ROLLBACK_ACTION, "RemoveExistingProducts"),
            format!(r#"{SPARE_ROLLBACK_ACTION} AND NOT (REMOVE="ALL")"#)
        );
    }

    /// #5494 — the per-user MSI has the list and the spare too, from the same DLL and in
    /// the same places, for a run with administrator rights. The spare has the rights of
    /// the person who started the run and never the system's: anybody may start this
    /// package, and Windows refuses the list to whoever may not write it. None of the
    /// actions that this module has for an older replacement is in it.
    #[test]
    fn the_per_user_msi_takes_a_delete_back_as_the_person_and_never_as_the_system() {
        let wxs = include_str!("../../../agents/roomlerd/wix/main.wxs");
        for (id, execute) in [(LIST_ACTION, "immediate"), (SPARE_ACTION, "deferred")] {
            let ca = declared(wxs, id);
            assert!(ca.contains("BinaryKey='RoomlerMsiCa'"), "{ca}");
            assert!(ca.contains(&format!("DllEntry='{id}'")), "{ca}");
            assert!(ca.contains(&format!("Execute='{execute}'")), "{ca}");
            assert!(ca.contains("Return='ignore'"), "{ca}");
        }
        assert!(declared(wxs, SPARE_ACTION).contains("Impersonate='yes'"));
        assert!(!wxs.contains("Impersonate='no'"));
        for (id, after) in [
            // Itself right behind InstallValidate (#5633).
            (LIST_ACTION, "ShowFilesAfterLook"),
            // Itself right behind InstallFiles (#5367).
            (SPARE_ACTION, "SettleFilesAside"),
        ] {
            assert_eq!(scheduled(wxs, id, after), r#"NOT (REMOVE="ALL")"#);
        }
        for id in [SPARE_ROLLBACK_ACTION, OLDER_ACTION, FINISHED_ACTION] {
            assert!(!wxs.contains(&format!("Id='{id}'")), "{id}");
        }
    }

    /// The `<CustomAction … Id='id' … />` element of an MSI's source, whatever the line ends.
    fn declared(wxs: &str, id: &str) -> String {
        wxs.match_indices(&format!("Id='{id}'"))
            .map(|(at, _)| wxs[..at].rfind('<').expect("inside an element"))
            .find(|&open| wxs[open + 1..].starts_with("CustomAction"))
            .map(|open| {
                let rest = &wxs[open..];
                rest[..rest.find("/>").expect("closed")].to_string()
            })
            .unwrap_or_else(|| panic!("<CustomAction Id='{id}'> declared"))
    }

    /// The condition under which an MSI's source schedules `action` right after `after`.
    fn scheduled(wxs: &str, action: &str, after: &str) -> String {
        let head = format!("<Custom Action='{action}' After='{after}'>");
        let at = wxs.find(&head).unwrap_or_else(|| panic!("{head}"));
        let rest = &wxs[at + head.len()..];
        rest[..rest.find("</Custom>").unwrap()].trim().to_string()
    }
}
