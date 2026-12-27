// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! An entry of the machine folder that another program has open and has not let
//! go of: every open of the folder's repair, check and reads ends, and says it
//! apart from "it is not there" and from "it is not the machine's".

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::test_support::{elevated_or_skip, enrolled_tree, junction, program_data};
use super::*;
use crate::no_wait::test_support::{Holder, Kind, within};

/// Far more than a call here takes that waits for nobody.
const AT_ONCE: Duration = Duration::from_secs(8);

/// Nothing repaired and nothing judged: what this account may read is taken,
/// so a case needs no administrator.
const BY_ITS_OPEN: Switches = Switches {
    repair: false,
    check: false,
    held: true,
};

/// A machine folder with a config, made by this process.
fn a_tree(root: &Path) -> MachineTree {
    let tree = MachineTree::under(root);
    std::fs::create_dir_all(tree.folder()).expect("the folder");
    std::fs::write(tree.config(), "agent_token = \"t\"\n").expect("the config");
    tree
}

fn ends<T: Send + 'static>(act: impl FnOnce() -> T + Send + 'static) -> T {
    within(AT_ONCE, act).expect("it waits for the other program")
}

#[test]
fn a_config_in_use_is_there_and_never_absent() {
    for kind in Kind::STOP_A_READ {
        let root = tempfile::tempdir().unwrap();
        let tree = a_tree(root.path());
        assert_eq!(private_machine_config(&tree, BY_ITS_OPEN), Ok(()));
        let holder = Holder::of(&tree.config(), kind);
        let of = tree.clone();
        let got = ends(move || private_machine_config(&of, BY_ITS_OPEN));
        assert!(matches!(got, Err(Refusal::Held(_))), "{kind:?}: {got:?}");
        let of = tree.clone();
        assert!(ends(move || machine_config_opens(&of, BY_ITS_OPEN)));
        let of = tree.clone();
        let opened = ends(move || match open_config(&of, &of.config()) {
            ConfigOpen::Held(why) => why,
            _ => panic!("{kind:?}: not held"),
        });
        assert!(opened.contains("config.toml"), "{opened}");
        drop(holder);
        assert_eq!(private_machine_config(&tree, BY_ITS_OPEN), Ok(()));
        std::fs::remove_file(tree.config()).unwrap();
        let got = private_machine_config(&tree, BY_ITS_OPEN);
        assert_eq!(got, Err(Refusal::Absent), "one that is not there is not");
        assert!(!machine_config_opens(&tree, BY_ITS_OPEN));
    }
}

/// The whole chain of a sealed machine folder: the config, and a key file that
/// the check judges with it.
#[test]
fn a_sealed_entry_in_use_is_held_and_not_refused_as_a_strangers() {
    if !elevated_or_skip("the check of an entry in use") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let tree = enrolled_tree(root.path());
    assert_eq!(private_machine_config(&tree, Switches::ON), Ok(()));
    let key = tree.keys().join("66f0c0ffee00000000000a01.json");
    for path in [tree.config(), key] {
        let holder = Holder::of(&path, Kind::Batch);
        let of = tree.clone();
        let got = ends(move || private_machine_config(&of, Switches::ON));
        assert!(
            matches!(got, Err(Refusal::Held(_))),
            "{}: {got:?}",
            path.display()
        );
        let of = tree.clone();
        assert!(ends(move || machine_config_opens(&of, Switches::ON)));
        drop(holder);
        assert_eq!(private_machine_config(&tree, Switches::ON), Ok(()));
    }
}

/// An open that may change the entry's DACL is told that it is in use, and
/// does not go on as one that may only read it.
#[test]
fn an_open_for_the_repair_does_not_fall_back_to_a_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file.txt");
    std::fs::write(&path, "x").unwrap();
    let of = path.clone();
    let free = win::open(&of, win::Kind::File, false, true).expect("opens");
    assert!(free.expect("there").writable, "control");
    // This holder is asked to let go by who may write, and by no reader.
    let _holder = Holder::of(&path, Kind::Filter);
    let got = ends(move || {
        win::open(&of, win::Kind::File, false, true).map(|e| e.map(|entry| entry.writable))
    });
    assert!(matches!(&got, Err(not) if not.held), "{got:?}");
}

#[test]
fn a_file_of_a_held_folder_in_use_is_said_to_be_so() {
    for open_for in [OpenFor::Read, OpenFor::Delete] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        std::fs::write(&path, "x").unwrap();
        let holder = Holder::of(&path, Kind::Batch);
        let at = root.path().to_path_buf();
        let not = ends(move || {
            let held = HeldPath::base(&at).unwrap().into_folder();
            held.file("file.txt", open_for).map(drop)
        })
        .expect_err("held");
        assert!(not.held && not.why.contains("file.txt"), "{not:?}");
        assert!(matches!(Refusal::from(not), Refusal::Held(_)));
        drop(holder);
        let held = HeldPath::base(root.path()).unwrap().into_folder();
        assert!(held.file("file.txt", open_for).unwrap().is_some());
        assert!(held.file("other.txt", open_for).unwrap().is_none());
        junction(&root.path().join("link"), root.path());
        let link = held.file("link", open_for).map(drop).expect_err("a link");
        assert!(
            !link.held && link.why.contains("not a plain file"),
            "{link:?}"
        );
    }
}

/// A range that another program has locked: the file opens, and cannot be read.
#[test]
fn a_file_with_a_locked_range_is_in_use() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file.txt");
    std::fs::write(&path, "x").unwrap();
    let locked = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    locked.lock().unwrap();
    let held = HeldPath::base(root.path()).unwrap();
    let refused = held.read_file("file.txt", 64).expect_err("locked");
    assert!(matches!(refused.why, Why::Held), "{refused}");
    let refused = held.read_file_tail("file.txt", 64).expect_err("locked");
    assert!(matches!(refused.why, Why::Held), "{refused}");
    let file = held.folder().file("file.txt", OpenFor::Read).unwrap();
    let not = file.expect("opens").read_bytes(64).expect_err("locked");
    assert!(not.held, "{not:?}");
    locked.unlock().unwrap();
    assert_eq!(held.read_file("file.txt", 64).unwrap().unwrap(), b"x");
}

/// An elevated save judges a file it would keep aside: one in use is not known
/// to be a stranger's, so the save stops, and the file stays where it is.
#[test]
fn a_file_in_use_is_not_judged_as_not_the_machines() {
    let root = tempfile::tempdir().unwrap();
    let tree = a_tree(root.path());
    let path = tree.config();
    assert!(
        judged_file(&root.path().join("none"), &Ok(()))
            .unwrap()
            .is_none()
    );
    let holder = Holder::of(&path, Kind::Batch);
    let of = path.clone();
    let why = ends(move || judged_file(&of, &Ok(()))).expect_err("not judged");
    assert!(why.contains("config.toml") && why.contains("run"), "{why}");
    drop(holder);
    assert!(judged_file(&path, &Ok(())).is_ok());
}

/// The entries of one pass share its time.
#[test]
fn a_pass_over_many_entries_in_use_takes_the_time_of_one() {
    if !elevated_or_skip("the repair of many entries in use") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let tree = enrolled_tree(&program_data(root.path()));
    let mut paths: Vec<PathBuf> = vec![tree.config(), tree.prev()];
    for n in 0..14 {
        let key = tree
            .keys()
            .join(format!("66f0c0ffee00000000000b{n:02}.json"));
        std::fs::write(&key, br#"{"version":1}"#).unwrap();
        paths.push(key);
    }
    let _holders: Vec<Holder> = paths.iter().map(|p| Holder::of(p, Kind::Batch)).collect();
    let start = Instant::now();
    let of = tree.clone();
    let got = ends(move || private_machine_config(&of, Switches::ON));
    let took = start.elapsed();
    assert!(matches!(got, Err(Refusal::Held(_))), "{got:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
}

/// The caller's deadline is the one of the whole pass.
#[test]
fn a_caller_with_time_asks_as_long_as_it_has() {
    let root = tempfile::tempdir().unwrap();
    let tree = a_tree(root.path()).asking_until(Deadline::after(AT_ONCE));
    let holder = Holder::of(&tree.config(), Kind::Batch).lets_go(Duration::from_millis(900));
    let got = within(AT_ONCE * 2, move || {
        private_machine_config(&tree, BY_ITS_OPEN)
    });
    assert_eq!(got, Some(Ok(())));
    holder.join().unwrap();
}
