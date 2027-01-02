// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5367 — the per-user package's files are out of the way when the old version goes and
//! the new one comes.
//!
//! A run without administrator rights can leave nothing to the next start of Windows, so
//! a file that is still at its path and in use ends it: `Error 1310`, exit 1603. The file
//! in use is mostly our own. The daemon runs from it until `StopOldDaemon`, which comes
//! after the copy on purpose: while a question stands on the screen, the daemon is the one
//! way for somebody who works from afar to see it.
//!
//! A program that runs can be renamed. So, with [`Files`] for what is done to the disk:
//!
//! | Step | When | Does |
//! |---|---|---|
//! | [`move_aside`] | deferred, right before the old version's removal | each of our files gets the name [`aside`] |
//! | [`put_back`] | its rollback, after Windows Installer has taken its own new files out and undone that removal | the file goes back |
//! | [`settle`] | deferred, right after `InstallFiles` | a file that the copy left alone, because the one there was as new, goes back |
//! | [`clear`] | commit | the files aside are deleted, those of an earlier run too |
//!
//! Before the removal and not only before the copy, because the removal is a run of its own,
//! by the old package's settings: with our files in use, Windows Installer there asks the
//! person about our own daemon, or, in a package from before #5355, closes whoever has one
//! of them open. Now it finds none of them.
//!
//! None of them fails an install. A file that another program holds past the wait stays
//! where it is, and the copy meets it as it did before there was this step.
//!
//! ## #5633 — out of Windows Installer's sight for a moment
//!
//! Right before it changes anything, Windows Installer looks who has a file of the package
//! open, and in a run with windows it asks the person to close them: our own daemon, where
//! the run has basic windows, as an uninstall from Windows' list of apps has. So for that
//! look alone the files have their names aside ([`hide`]), and right after it their own
//! again ([`put_back`]). Nobody is stopped for it, and nobody has to be started again where
//! the person cancels. It is all of them or none: where another program keeps one, the
//! question is a right one, and everything stays where it is while it stands.

use roomler_boot_ops::pending_ops::{join_list, split_list};

/// The deferred action, and the property that hands it its [`Aside`].
pub const MOVE_ACTION: &str = "MoveFilesAside";
/// Its rollback.
pub const BACK_ACTION: &str = "PutFilesBackOnRollback";
/// The deferred action behind the copy.
pub const SETTLE_ACTION: &str = "SettleFilesAside";
/// The commit action.
pub const CLEAR_ACTION: &str = "ClearFilesAside";
/// All of them take the same value.
pub const ACTIONS: [&str; 4] = [MOVE_ACTION, BACK_ACTION, SETTLE_ACTION, CLEAR_ACTION];

const END: &str = ".old";
const MARK_LEN: usize = 8;

/// The files of one run, by their full paths, and the mark in the names it gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aside {
    pub mark: u32,
    pub files: Vec<String>,
}

impl Aside {
    /// As one `CustomActionData` value.
    pub fn encode(&self) -> String {
        let mut parts = vec![mark_text(self.mark)];
        parts.extend(self.files.iter().cloned());
        join_list(&parts)
    }

    pub fn decode(value: &str) -> Option<Self> {
        let mut parts = split_list(value);
        if parts.is_empty() {
            return None;
        }
        let mark = read_mark(&parts.remove(0))?;
        Some(Self { mark, files: parts })
    }

    fn folders(&self) -> Vec<&str> {
        let mut folders: Vec<&str> = Vec::new();
        for (folder, _) in self.files.iter().filter_map(|file| split(file)) {
            if !folders.iter().any(|known| same(known, folder)) {
                folders.push(folder);
            }
        }
        folders
    }
}

fn mark_text(mark: u32) -> String {
    format!("{mark:0MARK_LEN$x}")
}

fn read_mark(text: &str) -> Option<u32> {
    let plain = text.len() == MARK_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    plain.then(|| u32::from_str_radix(text, 16).ok()).flatten()
}

/// The name `file` has while it is aside. It is no program's name, and none of the words
/// that Windows takes for an installer's.
pub fn aside(file: &str, mark: u32) -> String {
    format!("{file}.{}{END}", mark_text(mark))
}

/// The mark for a NEW file that is in the way of one that goes back.
fn in_the_way(mark: u32) -> u32 {
    mark.wrapping_add(1)
}

/// The file whose name `name` was before an [`aside`] of any run, or `None` for every
/// other name.
pub fn was(name: &str) -> Option<&str> {
    let (rest, mark) = name.strip_suffix(END)?.rsplit_once('.')?;
    read_mark(mark)?;
    (!rest.is_empty()).then_some(rest)
}

fn split(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once('\\')
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn name(path: &str) -> &str {
    split(path).map_or(path, |(_, name)| name)
}

/// What the steps do to the disk. A rename and a removal ask again for a file that
/// another program has open, for the time one step has in all.
pub trait Files {
    fn is_there(&self, path: &str) -> bool;
    /// Whatever is at `to` stays: the caller has looked.
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;
    fn remove(&self, path: &str) -> Result<(), String>;
    /// The names in `folder`; none where it cannot be read.
    fn names(&self, folder: &str) -> Vec<String>;
    fn log(&self, line: &str);
}

/// Each of our files that is at its path gets its name aside.
pub fn move_aside(m: &impl Files, run: &Aside) {
    let (mut moved, mut stay) = (0, 0);
    for file in run.files.iter().filter(|file| m.is_there(file)) {
        match m.rename(file, &aside(file, run.mark)) {
            Ok(()) => moved += 1,
            Err(why) => {
                stay += 1;
                m.log(&format!("aside: {} stays at its path: {why}", name(file)));
            }
        }
    }
    m.log(&format!(
        "aside: {moved} files moved aside, {stay} could not be"
    ));
}

/// The files that are hidden just now, as an [`Aside`]. Its name has lowercase letters, so
/// no command line sets it.
pub const HIDDEN_PROPERTY: &str = "RoomlerFilesHidden";

/// For the look alone: each of our files that is at its path gets its name aside, or none
/// does, and then the error names the one that stays. How many they are.
pub fn hide(m: &impl Files, run: &Aside) -> Result<usize, String> {
    let mut moved = Aside {
        mark: run.mark,
        files: Vec::new(),
    };
    for file in run.files.iter().filter(|file| m.is_there(file)) {
        if let Err(why) = m.rename(file, &aside(file, run.mark)) {
            put_back(m, &moved);
            return Err(format!("{} stays at its path: {why}", name(file)));
        }
        moved.files.push(file.clone());
    }
    Ok(moved.files.len())
}

/// Whether nothing of `run` is aside any more.
pub fn all_back(m: &impl Files, run: &Aside) -> bool {
    let mut files = run.files.iter();
    !files.any(|file| m.is_there(&aside(file, run.mark)))
}

/// A run that was ended while the files were hidden left them aside, with nothing at their
/// own paths. They go back before the next look: the steps behind it run our program.
pub fn mend(m: &impl Files, run: &Aside) {
    for file in run.files.iter().filter(|file| !m.is_there(file)) {
        let Some((folder, own)) = split(file) else {
            continue;
        };
        // The mark is the time, so the last name is the last run's.
        let names = m.names(folder);
        let of = |name: &&String| was(name).is_some_and(|was| same(was, own));
        let Some(last) = names.iter().filter(of).max() else {
            continue;
        };
        match m.rename(&format!("{folder}\\{last}"), file) {
            Ok(()) => m.log(&format!("aside: {own} is back from a run that was cut off")),
            Err(why) => m.log(&format!("aside: {last} did not go back: {why}")),
        }
    }
}

/// A rollback: each file that is aside goes back. The run's own new file is in its way
/// where Windows Installer could not take it out.
pub fn put_back(m: &impl Files, run: &Aside) {
    let mut back = 0;
    for file in &run.files {
        let from = aside(file, run.mark);
        if !m.is_there(&from) {
            continue;
        }
        if m.is_there(file)
            && let Err(why) = m.rename(file, &aside(file, in_the_way(run.mark)))
        {
            m.log(&format!(
                "aside: the new {} is in the way and stays: {why}",
                name(file)
            ));
            continue;
        }
        match m.rename(&from, file) {
            Ok(()) => back += 1,
            Err(why) => m.log(&format!("aside: {} did not go back: {why}", name(file))),
        }
    }
    m.log(&format!("aside: {back} files are back at their paths"));
}

/// A file that the copy put nothing in place of goes back.
pub fn settle(m: &impl Files, run: &Aside) {
    for file in &run.files {
        let from = aside(file, run.mark);
        if m.is_there(file) || !m.is_there(&from) {
            continue;
        }
        match m.rename(&from, file) {
            Ok(()) => m.log(&format!(
                "aside: {} is as new as the package's, and is back at its path",
                name(file)
            )),
            Err(why) => m.log(&format!("aside: {} did not go back: {why}", name(file))),
        }
    }
}

/// Whether `file` is here: at its path, or aside since a run that did not end. Windows
/// Installer undoes such a run as the next one begins, after that one's look, and only
/// then is the file back at its path, with our daemon running from it.
pub fn is_here(m: &impl Files, file: &str) -> bool {
    let aside = |(folder, own)| {
        let names = m.names(folder);
        names
            .iter()
            .filter_map(|name| was(name))
            .any(|was| same(was, own))
    };
    m.is_there(file) || split(file).is_some_and(aside)
}

/// What is aside in the folders of `run`, from this run or an earlier one, by its full
/// path. Only what has one of our names, and only where a file is at that name's own
/// path: what an interrupted run left may be the one copy there is.
pub fn left(m: &impl Files, run: &Aside) -> Vec<String> {
    let mut found = Vec::new();
    for folder in run.folders() {
        for entry in m.names(folder) {
            let Some(was) = was(&entry) else { continue };
            let file = format!("{folder}\\{was}");
            if run.files.iter().any(|ours| same(ours, &file)) && m.is_there(&file) {
                found.push(format!("{folder}\\{entry}"));
            }
        }
    }
    found
}

/// The run went through: nothing aside is needed any more. A program that still runs from
/// its file keeps that file, and the next run looks again.
pub fn clear(m: &impl Files, run: &Aside) {
    let (mut gone, mut kept) = (0, Vec::new());
    for file in left(m, run) {
        match m.remove(&file) {
            Ok(()) => gone += 1,
            Err(why) => kept.push(format!("{} ({why})", name(&file))),
        }
    }
    if gone > 0 || !kept.is_empty() {
        m.log(&format!(
            "aside: {gone} files deleted{}",
            if kept.is_empty() {
                String::new()
            } else {
                format!(
                    "; the next run of the package looks again at {}",
                    kept.join(", ")
                )
            }
        ));
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    const DIR: &str = r"C:\Users\a\AppData\Local\Programs\Roomler";

    /// A folder in memory: each path and what is in the file.
    #[derive(Default)]
    pub struct Folder {
        pub files: RefCell<BTreeMap<String, String>>,
        /// Open in a program that does not share its deletion.
        pub held: BTreeSet<String>,
        /// A program that runs: it can be renamed, and not be deleted. By its content.
        pub runs: BTreeSet<String>,
        pub said: RefCell<Vec<String>>,
    }

    impl Folder {
        pub fn with(files: &[(&str, &str)]) -> Self {
            let files = files
                .iter()
                .map(|(name, content)| (at(name), content.to_string()));
            Self {
                files: RefCell::new(files.collect()),
                ..Self::default()
            }
        }

        /// The names there with their content, sorted.
        fn all(&self) -> Vec<(String, String)> {
            let files = self.files.borrow();
            let files = files.iter();
            files
                .map(|(path, content)| (name(path).to_string(), content.clone()))
                .collect()
        }

        /// What `InstallFiles` does with `names` of the new release.
        fn copy(&self, names: &[&str]) {
            for name in names {
                let old = self.files.borrow_mut().insert(at(name), "new".into());
                assert_eq!(old, None, "{name} was still there");
            }
        }

        fn undo_copy(&self) {
            self.files.borrow_mut().retain(|_, c| c != "new");
        }
    }

    #[test]
    fn a_file_is_here_at_its_path_and_while_it_is_aside() {
        let here = |names: &[(&str, &str)]| is_here(&Folder::with(names), &at("roomlerd.exe"));
        assert!(here(&[("roomlerd.exe", "old")]));
        // A run that was killed: nothing is at the path until Windows undoes it.
        assert!(here(&[("roomlerd.exe.c94313e8.old", "old")]));
        assert!(here(&[("Roomlerd.EXE.c94313e8.old", "old")]));
        for other in [
            "roomlerdw.exe.c94313e8.old",
            "roomlerd.exe.old",
            "roomlerd.exe.version",
            "notes.txt",
        ] {
            assert!(!here(&[(other, "x")]), "{other}");
        }
        assert!(!here(&[]));
    }

    pub fn at(name: &str) -> String {
        format!("{DIR}\\{name}")
    }

    impl Files for Folder {
        fn is_there(&self, path: &str) -> bool {
            self.files.borrow().contains_key(path)
        }
        fn rename(&self, from: &str, to: &str) -> Result<(), String> {
            if self.held.contains(from) {
                return Err("another program has it open".into());
            }
            let mut files = self.files.borrow_mut();
            assert!(!files.contains_key(to), "{to} is there already");
            let content = files.remove(from).ok_or("not there")?;
            files.insert(to.to_string(), content);
            Ok(())
        }
        fn remove(&self, path: &str) -> Result<(), String> {
            let mut files = self.files.borrow_mut();
            let content = files.get(path).ok_or("not there")?;
            if self.runs.contains(content) || self.held.contains(path) {
                return Err("in use".into());
            }
            files.remove(path);
            Ok(())
        }
        fn names(&self, folder: &str) -> Vec<String> {
            let files = self.files.borrow();
            let here = files.keys().filter_map(|path| split(path));
            here.filter(|(of, _)| *of == folder)
                .map(|(_, name)| name.to_string())
                .collect()
        }
        fn log(&self, line: &str) {
            self.said.borrow_mut().push(line.to_string());
        }
    }

    pub fn run(names: &[&str]) -> Aside {
        Aside {
            mark: 0x00c0_ffee,
            files: names.iter().map(|name| at(name)).collect(),
        }
    }

    fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
        let of = of.iter();
        of.map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    const TWO: [&str; 2] = ["roomler.exe", "roomlerd.exe"];

    #[test]
    fn the_value_comes_back_as_it_was() {
        let one = run(&TWO);
        assert_eq!(Aside::decode(&one.encode()), Some(one));
        for wrong in ["", "|", r"C:\a|C:\b", "00c0ffe|x", "00C0FFEE|x"] {
            assert_eq!(Aside::decode(wrong), None, "{wrong}");
        }
    }

    /// Only a name that this step gives is one of its own.
    #[test]
    fn a_name_aside_is_told_from_every_other() {
        assert_eq!(aside("roomlerd.exe", 1), "roomlerd.exe.00000001.old");
        assert_eq!(was("roomlerd.exe.00000001.old"), Some("roomlerd.exe"));
        for other in [
            "roomlerd.exe",
            "roomlerd.exe.old",
            "roomler-desktop.exe.old.1",
            "roomlerd.exe.0000001.old",
            "roomlerd.exe.0000000g.old",
            "roomlerd.exe.00000001.OLD",
            "roomlerd.exe.00000001.old.txt",
            ".00000001.old",
            "notes.2026.old",
        ] {
            assert_eq!(was(other), None, "{other}");
        }
        let name = aside("roomlerd.exe", 0xffff_ffff).to_lowercase();
        for word in ["install", "setup", "update", "patch"] {
            assert!(!name.contains(word), "{name}");
        }
        assert!(!name.ends_with(".exe"), "{name}");
    }

    /// The daemon runs from its file, which stayed at the path: the copy goes through, and
    /// the old file goes once the daemon has left.
    #[test]
    fn a_program_that_runs_is_out_of_the_copys_way() {
        let run = run(&TWO);
        let mut dir = Folder::with(&[("roomler.exe", "old"), ("roomlerd.exe", "old daemon")]);
        dir.runs.insert("old daemon".into());
        move_aside(&dir, &run);
        dir.copy(&TWO);
        settle(&dir, &run);
        clear(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[
                ("roomler.exe", "new"),
                ("roomlerd.exe", "new"),
                ("roomlerd.exe.00c0ffee.old", "old daemon"),
            ])
        );
        // The next run, with the daemon gone.
        dir.runs.clear();
        let next = Aside { mark: 7, ..run };
        clear(&dir, &next);
        assert_eq!(
            dir.all(),
            pairs(&[("roomler.exe", "new"), ("roomlerd.exe", "new")])
        );
    }

    /// The first bar of #5367: wherever the run fails, the old files are at their paths.
    #[test]
    fn a_rollback_puts_the_old_files_back_wherever_it_starts() {
        let run = run(&TWO);
        let old = [("roomler.exe", "old"), ("roomlerd.exe", "old daemon")];
        // Before the copy, after it, and after what comes behind it.
        for step in 0..3 {
            let mut dir = Folder::with(&old);
            dir.runs.insert("old daemon".into());
            move_aside(&dir, &run);
            if step > 0 {
                dir.copy(&TWO);
            }
            if step > 1 {
                settle(&dir, &run);
            }
            dir.undo_copy();
            put_back(&dir, &run);
            assert_eq!(dir.all(), pairs(&old), "step {step}");
        }
        // Windows Installer cannot take its own new file out: a daemon runs from it.
        let mut dir = Folder::with(&old);
        move_aside(&dir, &run);
        dir.copy(&TWO);
        dir.runs.insert("new".into());
        put_back(&dir, &run);
        let there = dir.all();
        assert_eq!(there.len(), 4, "{there:?}");
        for (name, content) in pairs(&old) {
            assert!(there.contains(&(name, content)), "{there:?}");
        }
        // And what is aside from it goes with the next run that works.
        dir.runs.clear();
        clear(&dir, &run);
        assert_eq!(dir.all(), pairs(&old));
    }

    /// The same release over files that nothing is registered for: Windows Installer
    /// leaves a file of an equal version alone, and decides that before it is moved.
    #[test]
    fn a_file_the_copy_left_alone_is_back_at_its_path() {
        let run = run(&TWO);
        let dir = Folder::with(&[("roomler.exe", "same"), ("roomlerd.exe", "older")]);
        move_aside(&dir, &run);
        dir.copy(&["roomlerd.exe"]);
        settle(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[
                ("roomler.exe", "same"),
                ("roomlerd.exe", "new"),
                ("roomlerd.exe.00c0ffee.old", "older"),
            ])
        );
        clear(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[("roomler.exe", "same"), ("roomlerd.exe", "new")])
        );
    }

    /// Somebody else's program keeps the file: it stays, and is named.
    #[test]
    fn a_held_file_stays_and_the_others_move() {
        let run = run(&TWO);
        let mut dir = Folder::with(&[("roomler.exe", "old"), ("roomlerd.exe", "old")]);
        dir.held.insert(at("roomlerd.exe"));
        move_aside(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[("roomler.exe.00c0ffee.old", "old"), ("roomlerd.exe", "old"),])
        );
        let said = dir.said.borrow().join("\n");
        assert!(said.contains("roomlerd.exe stays at its path"), "{said}");
        put_back(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[("roomler.exe", "old"), ("roomlerd.exe", "old")])
        );
    }

    /// #5633 — for the look every file of ours is away, the daemon runs on, and after it the
    /// folder is as it was.
    #[test]
    fn the_look_finds_no_file_of_ours_and_then_all_of_them_are_back() {
        let run = run(&["roomler.exe", "roomlerd.exe", "wintun.dll"]);
        let old = [("roomler.exe", "old"), ("roomlerd.exe", "old daemon")];
        let mut dir = Folder::with(&old);
        dir.runs.insert("old daemon".into());
        // wintun.dll is not there: a repair is run over it.
        assert_eq!(hide(&dir, &run), Ok(2));
        assert!(!run.files.iter().any(|file| dir.is_there(file)));
        assert!(!all_back(&dir, &run));
        put_back(&dir, &run);
        assert!(all_back(&dir, &run));
        assert_eq!(dir.all(), pairs(&old));
        // Once more, as the install ends: there is nothing left to do.
        put_back(&dir, &run);
        assert_eq!(dir.all(), pairs(&old));
    }

    /// All of them or none: while Windows Installer asks about the program that keeps one,
    /// the others are at their paths, whichever file it is.
    #[test]
    fn nothing_is_hidden_where_another_program_keeps_a_file() {
        let run = run(&TWO);
        let old = [("roomler.exe", "old"), ("roomlerd.exe", "old")];
        for kept in TWO {
            let mut dir = Folder::with(&old);
            dir.held.insert(at(kept));
            let why = hide(&dir, &run).expect_err("one of them is held");
            assert!(why.starts_with(kept), "{why}");
            assert!(all_back(&dir, &run));
            assert_eq!(dir.all(), pairs(&old), "{kept}");
        }
    }

    /// Ended in just that moment, Windows Installer leaves nobody who puts them back. The
    /// next run does, and of two it takes the later one's.
    #[test]
    fn a_run_that_was_cut_off_is_mended_by_the_next() {
        let run = run(&TWO);
        let dir = Folder::with(&[
            ("roomler.exe", "here"),
            ("roomler.exe.00000002.old", "from an update"),
            ("roomlerd.exe.00000002.old", "from an update"),
            ("roomlerd.exe.0000a001.old", "hidden"),
            ("roomlerdw.exe.0000a001.old", "no file of this run"),
        ]);
        mend(&dir, &run);
        assert_eq!(
            dir.all(),
            pairs(&[
                ("roomler.exe", "here"),
                ("roomler.exe.00000002.old", "from an update"),
                ("roomlerd.exe", "hidden"),
                ("roomlerd.exe.00000002.old", "from an update"),
                ("roomlerdw.exe.0000a001.old", "no file of this run"),
            ])
        );
        // Nothing of ours is there at all: nothing is made up.
        let none = Folder::with(&[("notes.txt", "a person's")]);
        mend(&none, &run);
        assert_eq!(none.all(), pairs(&[("notes.txt", "a person's")]));
    }

    /// Nobody else's file is taken for one of ours, and the only copy there is stays.
    #[test]
    fn only_our_own_leftovers_are_deleted() {
        let run = run(&TWO);
        let keep = [
            ("notes.txt.00000001.old", "a person's"),
            ("roomler-desktop.exe.old", "the app's"),
            ("roomler.exe.00000002.old", "the only copy"),
            ("roomlerd.exe", "new"),
            ("roomlerd.exe.old", "a person's"),
        ];
        let dir = Folder::with(&keep);
        let extra = ("roomlerd.exe.00000003.old", "from an earlier run");
        dir.files.borrow_mut().insert(at(extra.0), extra.1.into());
        clear(&dir, &run);
        assert_eq!(dir.all(), pairs(&keep));
    }
}
